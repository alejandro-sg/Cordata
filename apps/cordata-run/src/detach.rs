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
pub(crate) fn stopped(state: &str) -> bool {
    TERMINAL.contains(&state) || matches!(state, "paused" | "to_review" | "usage_low" | "awaiting_secrets")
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
    use harness_notify::Notifier as _;
    let _ = harness_notify::Osascript.notify(&harness_ui_model::Notification { title: title.to_owned(), body: body.to_owned() });
}

/// Called when a detached or box-hosted run stops.
pub fn announce(run_id: &str, state: &str) {
    if !stopped(state) {
        return;
    }
    if std::env::var_os(DETACHED_ENV).is_some() {
        let (title, body) = outcome_message(run_id, state);
        notify(&title, &body);
    }
    // Optional phone push via `harness-notify::ntfy` (R3, R-05: minimal payload, token on stdin). The server and topic
    // are not secret; the access token is (AGENTS.md invariant 2): it comes only from the unit's systemd credentials
    // (`LoadCredential=ntfy-token`), never from the environment, which every child of this process would inherit.
    use harness_security::credentials::{CredentialSource as _, CredentialUri, SystemdCredentials};
    let (Ok(server), Ok(topic)) = (std::env::var("CORDATA_NTFY_SERVER"), std::env::var("CORDATA_NTFY_TOPIC")) else { return };
    let Some(token) = SystemdCredentials::from_process().and_then(|c| c.get(&CredentialUri::Named(NTFY_TOKEN_CREDENTIAL.into())).ok()) else { return };
    let target = harness_notify::ntfy::Target { server, topic };
    if let Ok(pub_req) = harness_notify::ntfy::publish(&target, run_id, ntfy_state(state), "cordata", true) {
        let _ = harness_notify::ntfy::send_with("curl", &pub_req, token.expose());
    }
}

/// The systemd credential name that holds the ntfy access token on a box.
pub const NTFY_TOKEN_CREDENTIAL: &str = "ntfy-token";

/// The state a phone push names for a run that stopped in `state` (one of `harness_notify::ntfy::STATES`).
pub fn ntfy_state(state: &str) -> &'static str {
    match state {
        "done" => "done",
        "to_review" => "to_review",
        "paused" | "usage_low" | "awaiting_secrets" => "needs_you",
        _ => "failed",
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
    // An attached client keeps a box up (R4 idle rule) for as long as it is here.
    let _attached = crate::idle::AttachMarker::new(&home);
    let log = log_path(&home, run_id);
    let events = crate::display::events_path(&home, run_id);
    // A run started in another terminal (not --detach) has no console log: its recorded events are followed instead.
    let mut via_events = false;
    let mut last_usage = String::new();
    let mut pos = 0u64;
    let mut idle_after_stop = 0;
    let mut starting = 0;
    loop {
        let state = store_sqlite::SqliteStore::open_default().ok().and_then(|s| machine::load(&s, run_id)).map(|r| r.state);
        let Some(state) = state else {
            // A run just started with --detach has its log before its record: wait for the record, not refuse.
            if log.exists() && starting < STARTING_WAIT {
                starting += 1;
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
            eprintln!("no run {run_id}");
            return 2;
        };
        if pos == 0 && !via_events && !log.exists() && !stopped(&state) {
            println!("{run_id} is running in another terminal (not --detach); following its events instead");
            via_events = true;
        }
        let mut grew = false;
        if let Ok(mut file) = std::fs::File::open(if via_events { &events } else { &log })
            && file.seek(SeekFrom::Start(pos)).is_ok()
        {
            let mut buf = Vec::new();
            if file.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                if via_events {
                    let complete = buf.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
                    pos += complete as u64;
                    for line in String::from_utf8_lossy(&buf[..complete]).lines() {
                        if let Ok(ev) = harness_protocol::decode_ndjson_line::<harness_protocol::RunEvent>(line.trim()) {
                            crate::display::print_run_event(false, &mut last_usage, &ev);
                        }
                    }
                    grew = complete > 0;
                } else {
                    pos += buf.len() as u64;
                    print!("{}", String::from_utf8_lossy(&buf));
                    grew = true;
                }
            }
        } else if pos == 0 && !via_events && !log.exists() && stopped(&state) {
            println!("{run_id}: {state} (no console log: it was not started with --detach)");
            return i32::from(!matches!(state.as_str(), "done" | "to_review"));
        }
        if stopped(&state) && !grew {
            // One more quiet pass after the state changes, so the last lines the run printed are not cut off.
            idle_after_stop += 1;
            if idle_after_stop >= 2 {
                return i32::from(!matches!(state.as_str(), "done" | "to_review"));
            }
        } else {
            idle_after_stop = 0;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Longest line a peer may send to `attach --json`.
const ATTACH_MAX_LINE: usize = 64 * 1024;
/// How long `attach --json` waits for the peer's `Hello` before refusing.
/// Seconds `attach` waits for a just-detached run's record before saying there is no such run.
const STARTING_WAIT: u32 = 30;

const ATTACH_HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// `cordata attach RUN_ID --json`: live NDJSON push stream starting with `Hello`, reading optional `Hello` +
/// `ControlCommand` NDJSON frames from stdin and forwarding them to the running run (harness RFC M7).
pub async fn attach_json(run_id: &str) -> i32 {
    use harness_protocol::{ControlCommand, HandshakeError, Hello, PeerKind, RunEvent, decode_ndjson_line};
    use tokio::io::AsyncWriteExt;

    let environ = harness_security::env::vars();
    let home = crate::cli::cordata_home(&environ);
    let _attached = crate::idle::AttachMarker::new(&home);
    let mark = _attached.path();
    let art_dir = machine::artifacts_dir(&home, run_id);
    let events_file = crate::display::events_path(&home, run_id);

    let local_hello = Hello::new(PeerKind::Runner, "localhost", [0; 16]);
    let mut stdout = tokio::io::stdout();
    if stdout.write_all(local_hello.to_ndjson_line().as_bytes()).await.is_err() || stdout.flush().await.is_err() {
        return 1;
    }

    // The peer's lines come from a plain thread, not tokio's stdin: a blocking read there would hold the runtime open
    // after the run stops (M7 review). Each line is capped; a longer one ends the peer's input.
    let (lines_tx, mut lines_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        use std::io::{BufRead as _, Read as _};
        let stdin = std::io::stdin();
        let mut lock = stdin.lock();
        loop {
            let mut buf = Vec::new();
            match (&mut lock).take(ATTACH_MAX_LINE as u64 + 1).read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) if buf.len() > ATTACH_MAX_LINE => break,
                Ok(_) => {
                    if lines_tx.send(String::from_utf8_lossy(&buf).into_owned()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    // Hello first, both ways: nothing is streamed until the peer's Hello arrives and matches (harness RFC M7).
    let peer = match tokio::time::timeout(ATTACH_HELLO_TIMEOUT, lines_rx.recv()).await {
        Ok(Some(line)) => Hello::from_ndjson_line(&line),
        Ok(None) => Err(HandshakeError::UnexpectedEof),
        Err(_) => Err(HandshakeError::InvalidFrame(format!("no Hello within {}s", ATTACH_HELLO_TIMEOUT.as_secs()))),
    };
    if let Err(e) = peer.and_then(|p| local_hello.negotiate(&p)) {
        eprintln!("handshake failed: {e}");
        return 1;
    }
    let art_for_stdin = art_dir.clone();
    tokio::spawn(async move {
        while let Some(line) = lines_rx.recv().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match decode_ndjson_line::<ControlCommand>(trimmed) {
                Ok(cmd) => {
                    // Only genuine post-handshake control commands mark the attached client as active (R4).
                    if let Some(mark) = &mark {
                        crate::idle::touch(mark);
                    }
                    let _ = crate::controls::send_command(&art_for_stdin, cmd);
                }
                Err(e) => eprintln!("cordata-run attach: invalid control command: {e}"),
            }
        }
    });

    // Wait briefly for the run record if the run directory was just created by `--detach`.
    let load_state = || store_sqlite::SqliteStore::open_default().ok().and_then(|s| machine::load(&s, run_id)).map(|r| r.state);
    let mut state = load_state();
    if state.is_none() && art_dir.exists() {
        for _ in 0..STARTING_WAIT * 4 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            state = load_state();
            if state.is_some() {
                break;
            }
        }
    }
    if state.is_none() {
        eprintln!("no run {run_id}");
        return 2;
    }

    let mut pos = 0u64;
    let mut idle_after_stop = 0;
    loop {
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
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every stopped state maps to a state an ntfy message may name, and a run waiting on secrets needs you.
    #[test]
    fn every_stopped_state_has_an_ntfy_state() {
        for state in TERMINAL.iter().copied().chain(["paused", "to_review", "usage_low", "awaiting_secrets"]) {
            assert!(stopped(state));
            assert!(harness_notify::ntfy::STATES.contains(&ntfy_state(state)), "{state}");
        }
        assert_eq!(ntfy_state("awaiting_secrets"), "needs_you");
    }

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
        assert!(stopped("done") && stopped("paused") && stopped("cancelled") && stopped("awaiting_secrets"));
    }
}
