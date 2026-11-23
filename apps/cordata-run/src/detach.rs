//! A run that outlives its terminal: where its output goes, keeping the Mac awake for it, telling you when it stops,
//! and `cordata attach` to watch it again.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use cordata_orchestrator::machine::{self, TERMINAL};

/// Set in the environment of a detached run so it announces how it ended.
pub const DETACHED_ENV: &str = "CORDATA_DETACHED";

/// Where a detached run's console output goes.
pub fn log_path(home: &Path, run_id: &str) -> PathBuf {
    machine::artifacts_dir(home, run_id).join("run.log")
}

/// The arguments a detached run re-executes itself with: `args` (subcommand first) without `--detach`, plus
/// `--run-id <id>` when one was minted. Both edits stop at a `--`: what follows is the goal, kept verbatim, so a goal
/// that reads `--detach` stays the goal and the id never lands inside it (B6: `/run` passes the goal after `--`).
pub fn reexec_args(args: &[String], minted_id: Option<&str>) -> Vec<String> {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let mut out: Vec<String> = args[..end].iter().filter(|a| *a != "--detach").cloned().collect();
    if let Some(id) = minted_id {
        out.extend(["--run-id".to_owned(), id.to_owned()]);
    }
    out.extend(args[end..].iter().cloned());
    out
}

/// States where the run has stopped and is waiting on a person or is over.
fn stopped(state: &str) -> bool {
    TERMINAL.contains(&state) || matches!(state, "paused" | "to_review" | "usage_low")
}

/// The notification for a run that stopped in `state`: (title, body). Only the run id and state are shown; the goal and
/// reasons can carry text from the project or a worker.
pub fn outcome_message(run_id: &str, state: &str) -> (String, String) {
    let title = match state {
        "done" => "Cordata run finished",
        "to_review" => "Cordata run is ready to review",
        "paused" | "usage_low" => "Cordata run needs you",
        "failed" | "budget_exhausted" => "Cordata run stopped",
        "cancelled" => "Cordata run cancelled",
        _ => "Cordata run stopped",
    };
    (title.to_owned(), format!("{run_id}: {state}"))
}

/// Post a macOS notification. The text goes in as arguments, never into the script, so it cannot be read as AppleScript.
/// Best effort: a failure here must not change how the run ended.
pub fn notify(title: &str, body: &str) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let script = "on run argv\ndisplay notification (item 2 of argv) with title (item 1 of argv)\nend run";
    let _ = std::process::Command::new("osascript")
        .args(["-e", script, "--", title, body])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Called when a detached run stops.
pub fn announce(run_id: &str, state: &str) {
    if std::env::var_os(DETACHED_ENV).is_some() && stopped(state) {
        let (title, body) = outcome_message(run_id, state);
        notify(&title, &body);
    }
}

/// Keep the Mac from idle-sleeping for as long as process `pid` lives (`caffeinate -i -w`). It exits with the process.
pub fn keep_awake(pid: u32) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let _ = std::process::Command::new("caffeinate")
        .args(["-i", "-w", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// `cordata attach RUN_ID`: print a detached run's output so far, follow it, and return when the run stops. Exit 0 when
/// it ended `done`.
pub fn attach(run_id: &str) -> i32 {
    let environ: std::collections::HashMap<String, String> = harness_security::env::vars();
    let home = crate::cli::cordata_home(&environ);
    let log = log_path(&home, run_id);
    let mut pos = 0u64;
    let mut idle_after_stop = 0;
    loop {
        let state = store_sqlite::SqliteStore::open_default().ok().and_then(|s| machine::load(&s, run_id)).map(|r| r.state);
        let Some(state) = state else {
            eprintln!("no run {run_id}");
            return 2;
        };
        let mut grew = false;
        if let Ok(mut file) = std::fs::File::open(&log)
            && file.seek(SeekFrom::Start(pos)).is_ok()
        {
            let mut buf = Vec::new();
            if file.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                pos += buf.len() as u64;
                print!("{}", String::from_utf8_lossy(&buf));
                grew = true;
            }
        } else if pos == 0 && !log.exists() && stopped(&state) {
            println!("{run_id}: {state} (no console log: it was not started with --detach)");
            return i32::from(state != "done");
        }
        if stopped(&state) && !grew {
            // One more quiet pass after the state changes, so the last lines the run printed are not cut off.
            idle_after_stop += 1;
            if idle_after_stop >= 2 {
                return i32::from(state != "done");
            }
        } else {
            idle_after_stop = 0;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// `cordata attach RUN_ID --json`: live NDJSON push stream starting with `Hello`, reading optional `Hello` +
/// `ControlCommand` NDJSON frames from stdin and forwarding them to the running run (harness RFC M7).
pub async fn attach_json(run_id: &str) -> i32 {
    use harness_protocol::{ControlCommand, HandshakeError, Hello, PeerKind, RunEvent, decode_ndjson_line};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let environ = harness_security::env::vars();
    let home = crate::cli::cordata_home(&environ);
    let art_dir = machine::artifacts_dir(&home, run_id);
    let events_file = crate::display::events_path(&home, run_id);

    let local_hello = Hello::new(PeerKind::Runner, "localhost", [0; 16]);
    let mut stdout = tokio::io::stdout();
    if stdout.write_all(local_hello.to_ndjson_line().as_bytes()).await.is_err() || stdout.flush().await.is_err() {
        return 1;
    }

    let (handshake_err_tx, mut handshake_err_rx) = tokio::sync::oneshot::channel::<HandshakeError>();
    let art_for_stdin = art_dir.clone();
    let hello_for_stdin = local_hello.clone();
    tokio::spawn(async move {
        let mut stdin = BufReader::new(tokio::io::stdin());
        let mut line = String::new();
        match stdin.read_line(&mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                let peer = match Hello::from_ndjson_line(&line) {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = handshake_err_tx.send(e);
                        return;
                    }
                };
                if let Err(e) = hello_for_stdin.negotiate(&peer) {
                    let _ = handshake_err_tx.send(e);
                    return;
                }
            }
        }
        loop {
            line.clear();
            match stdin.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    match decode_ndjson_line::<ControlCommand>(trimmed) {
                        Ok(cmd) => {
                            let _ = crate::controls::send_command(&art_for_stdin, cmd);
                        }
                        Err(e) => {
                            eprintln!("cordata-run attach: invalid control command: {e}");
                        }
                    }
                }
            }
        }
    });

    // Wait briefly for the run record if the run directory was just created by `--detach`.
    let load_state = || store_sqlite::SqliteStore::open_default().ok().and_then(|s| machine::load(&s, run_id)).map(|r| r.state);
    let mut state = load_state();
    if state.is_none() && art_dir.exists() {
        for _ in 0..40 {
            tokio::select! {
                err = &mut handshake_err_rx => {
                    if let Ok(e) = err {
                        eprintln!("handshake failed: {e}");
                    }
                    return 1;
                }
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
            state = load_state();
            if state.is_some() {
                break;
            }
        }
    }
    if state.is_none() {
        // Give a client with an incompatible Hello a moment to be noticed before reporting missing run.
        tokio::select! {
            err = &mut handshake_err_rx => {
                if let Ok(e) = err {
                    eprintln!("handshake failed: {e}");
                    return 1;
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
        eprintln!("no run {run_id}");
        return 2;
    }

    let mut pos = 0u64;
    let mut idle_after_stop = 0;
    loop {
        if let Ok(e) = handshake_err_rx.try_recv() {
            eprintln!("handshake failed: {e}");
            return 1;
        }
        let Some(cur_state) = load_state() else {
            eprintln!("no run {run_id}");
            return 2;
        };
        let mut grew = false;
        if let Ok(mut file) = std::fs::File::open(&events_file)
            && file.seek(SeekFrom::Start(pos)).is_ok()
        {
            let mut buf = Vec::new();
            if file.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                let complete = buf.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
                if complete > 0 {
                    pos += complete as u64;
                    let text = String::from_utf8_lossy(&buf[..complete]);
                    for raw_line in text.lines() {
                        let trimmed = raw_line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(ev) = decode_ndjson_line::<RunEvent>(trimmed) {
                            let mut wire = ev.to_line();
                            wire.push('\n');
                            if stdout.write_all(wire.as_bytes()).await.is_err() {
                                return 1;
                            }
                            grew = true;
                        }
                    }
                    if grew && stdout.flush().await.is_err() {
                        return 1;
                    }
                }
            }
        }
        if stopped(&cur_state) && !grew {
            idle_after_stop += 1;
            if idle_after_stop >= 2 {
                return i32::from(cur_state != "done");
            }
        } else {
            idle_after_stop = 0;
        }
        tokio::select! {
            err = &mut handshake_err_rx => {
                if let Ok(e) = err {
                    eprintln!("handshake failed: {e}");
                }
                return 1;
            }
            _ = tokio::time::sleep(Duration::from_millis(40)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_detached_reexec_keeps_the_goal_after_the_separator() {
        let s = |v: &[&str]| v.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            reexec_args(&s(&["run", "--detach", "--cwd", "/p", "--", "--detach -x"]), Some("run-a")),
            s(&["run", "--cwd", "/p", "--run-id", "run-a", "--", "--detach -x"]),
        );
        assert_eq!(reexec_args(&s(&["run", "goal", "--detach"]), None), s(&["run", "goal"]));
    }

    #[test]
    fn log_lives_beside_the_run() {
        let p = log_path(Path::new("/h"), "run-1");
        assert_eq!(p, PathBuf::from("/h/orchestrator/run-1/run.log"));
    }

    #[test]
    fn messages_name_the_state_and_nothing_else() {
        assert_eq!(outcome_message("run-1", "done"), ("Cordata run finished".into(), "run-1: done".into()));
        assert_eq!(outcome_message("run-1", "paused").0, "Cordata run needs you");
        assert_eq!(outcome_message("run-1", "to_review").0, "Cordata run is ready to review");
        assert_eq!(outcome_message("run-1", "failed").0, "Cordata run stopped");
    }

    #[test]
    fn running_states_are_not_stops() {
        assert!(!stopped("execute"));
        assert!(!stopped("plan"));
        assert!(stopped("done") && stopped("paused") && stopped("cancelled"));
    }
}
