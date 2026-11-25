//! `cordata-run serve-ssh -c COMMAND` (harness RFC R2, R-08, Q27): the login shell of uid `cordata` on a box, so
//! `ssh box -- COMMAND` can run only these, and never through a shell:
//!
//! | command                | runs                                        |
//! |------------------------|---------------------------------------------|
//! | `status [--json]`      | `cordata-run status --json`                 |
//! | `show RUN [--json]`    | `cordata-run show RUN [--json]`             |
//! | `attach RUN [--json]`  | `cordata-run attach RUN [--json]`           |
//! | `board RUN [--json]`   | `cordata-run board RUN [--json]`            |
//! | `answer RUN ASK TEXT…` | an `answer` line for the step waiting on you, if ASK is its single-use ask id |
//! | `pause RUN`            | a `pause` line in the run's control file    |
//! | `stop RUN`             | a `cancel` line in the run's control file   |
//! | `pull RUN`             | the run's published ref, as a git bundle    |
//! | `receive-bundle RUN`   | a new run from stdin: one JSON line `{"goal"}`, then a git bundle (at most 100 MB); its unit starts it |
//!
//! Anything else is refused (exit 126) with nothing run. The command is split on spaces; every word is a plain word
//! (letters, digits, `.`, `_`, `:`, `/`, `=`, `@`, `-`) except an answer's text, which is one argument, never parsed.
//! Who sent a mutating command is recorded with it (`by`). A command for a run that does not exist writes nothing.
//! As the login shell it is started as `cordata-run -c COMMAND` (or as `-cordata-run` for an interactive login, refused);
//! `main` routes both here before parsing anything else. A full shell is a separate login as your own account.

use std::path::Path;

/// What an allowed command does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Allowed {
    /// Run this binary with these arguments.
    Run(Vec<String>),
    Pause(String),
    Stop(String),
    Pull(String),
    /// A new remote run: its goal and bundle come on stdin (`remote_run::receive`).
    Receive(String),
    /// The person's answer, as typed, for the step the run is waiting on.
    Answer { run: String, ask: String, text: String },
}

const MAX_COMMAND: usize = 4096;

fn plain(word: &str) -> bool {
    remote_ssh::valid_word(word)
}

/// Valid run identifier: 1..=128 ASCII alphanumeric, `-`, or `_` bytes (safe for paths, git refs, and systemd units).
pub fn valid_run_id(word: &str) -> bool {
    (1..=128).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn run_id(word: &str) -> Result<String, String> {
    if valid_run_id(word) { Ok(word.to_owned()) } else { Err(format!("not a run id: {word:?}")) }
}

/// Check one command against the allowlist. Pure: nothing runs here.
pub fn parse(command: &str) -> Result<Allowed, String> {
    if command.len() > MAX_COMMAND || command.chars().any(|c| c.is_control()) {
        return Err("a command is one line of at most 4096 characters".into());
    }
    let mut words: Vec<&str> = command.split(' ').filter(|w| !w.is_empty()).collect();
    if matches!(words.first(), Some(&"cordata-run" | &"cordata")) {
        words.remove(0);
    }
    let Some((&verb, rest)) = words.split_first() else { return Err("no command: this login runs only status, show, attach, board, answer, pause, stop, pull and receive-bundle".into()) };
    if verb == "answer" {
        let (Some(id), Some(ask), Some(_)) = (rest.first(), rest.get(1), rest.get(2)) else { return Err("answer RUN ASK TEXT".into()) };
        let id = run_id(id)?;
        let ask_ok = ask.strip_prefix("ask-").is_some_and(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()));
        if !ask_ok {
            return Err(format!("not an ask id: {ask:?}"));
        }
        // The text is everything after the ask id, as typed: one value, never parsed.
        // From the byte just after the ask word, whatever spacing came before it.
        let after_verb = &command[command.find("answer").map_or(command.len(), |i| i + "answer".len())..];
        let after_id = &after_verb[after_verb.find(id.as_str()).map_or(after_verb.len(), |i| i + id.len())..];
        let text = after_id[after_id.find(*ask).map_or(after_id.len(), |i| i + ask.len())..].trim();
        return Ok(Allowed::Answer { run: id, ask: (*ask).to_owned(), text: text.to_owned() });
    }
    if let Some(bad) = rest.iter().find(|w| !plain(w)) {
        return Err(format!("not a plain word: {bad:?}"));
    }
    let json = |extra: &[&str]| -> Result<bool, String> {
        match extra {
            [] => Ok(false),
            ["--json"] => Ok(true),
            other => Err(format!("unexpected: {}", other.join(" "))),
        }
    };
    match (verb, rest) {
        ("status", extra) => {
            json(extra)?;
            Ok(Allowed::Run(vec!["status".into(), "--json".into()]))
        }
        (verb @ ("show" | "attach" | "board"), [id, extra @ ..]) => {
            let mut argv = vec![verb.to_owned(), run_id(id)?];
            if json(extra)? {
                argv.push("--json".into());
            }
            Ok(Allowed::Run(argv))
        }
        ("pause", [id]) => Ok(Allowed::Pause(run_id(id)?)),
        ("stop", [id]) => Ok(Allowed::Stop(run_id(id)?)),
        ("pull", [id]) => Ok(Allowed::Pull(run_id(id)?)),
        ("receive-bundle", [id]) => Ok(Allowed::Receive(run_id(id)?)),
        _ => Err(format!("not allowed here: {verb} (this login runs only status, show, attach, board, answer, pause, stop, pull and receive-bundle)")),
    }
}

/// Who sent it: the login and the SSH client address.
fn sender() -> String {
    let user = std::env::var("USER").unwrap_or_default();
    let client = std::env::var("SSH_CONNECTION").ok().and_then(|c| c.split(' ').next().map(str::to_owned)).unwrap_or_else(|| "local".into());
    format!("ssh:{user}@{client}")
}

pub fn serve_ssh_cmd(command: Option<&str>) -> i32 {
    let allowed = match command.map(parse) {
        Some(Ok(allowed)) => allowed,
        Some(Err(why)) => {
            eprintln!("refused: {why}");
            return 126;
        }
        None => {
            eprintln!("refused: this login has no shell; run status, show, attach, board, answer, pause, stop, pull or receive-bundle");
            return 126;
        }
    };
    let environ = harness_security::env::vars();
    let home = crate::cli::cordata_home(&environ);
    let run_dir = |id: &str| cordata_orchestrator::machine::artifacts_dir(&home, id);
    let result = match allowed {
        Allowed::Run(mut argv) => {
            let exe = match std::env::current_exe() {
                Ok(exe) => exe,
                Err(e) => {
                    eprintln!("cannot find myself: {e}");
                    return 1;
                }
            };
            let status = std::process::Command::new(exe).args(argv.drain(..)).status();
            return status.map_or(1, |s| s.code().unwrap_or(1));
        }
        Allowed::Pause(id) | Allowed::Stop(id) | Allowed::Answer { run: id, .. } if !run_dir(&id).is_dir() => Err(std::io::Error::other(format!("no run {id}"))),
        Allowed::Pause(id) => crate::controls::request(&run_dir(&id), "pause", false, false, &sender()).map(|()| Vec::new()),
        Allowed::Stop(id) => crate::controls::request(&run_dir(&id), "cancel", false, false, &sender()).map(|()| Vec::new()),
        Allowed::Answer { run, ask, text } => match waiting_step(&crate::display::events_path(&home, &run)) {
            // Spend first, atomically: of two answers sent at once, one gets the id; a failed write gives it back.
            Some((step, waiting)) if waiting == ask => match spend(&run_dir(&run), &ask) {
                Ok(()) => crate::controls::answer(&run_dir(&run), &step, &text, &sender()).map(|()| Vec::new()).inspect_err(|_| unspend(&run_dir(&run), &ask)),
                Err(_) => Err(std::io::Error::other(format!("{ask} was answered already"))),
            },
            Some(_) => Err(std::io::Error::other(format!("{ask} is not the question {run} is waiting on, or it was answered already"))),
            None => Err(std::io::Error::other(format!("{run} is not waiting on an answer"))),
        },
        Allowed::Pull(id) => remote_ssh::bundle::pull(&mirror(&home), &id).map_err(|e| std::io::Error::other(e.to_string())),
        Allowed::Receive(id) => receive_cmd(&home, &id),
    };
    match result {
        Ok(bytes) => {
            use std::io::Write as _;
            let mut out = std::io::stdout();
            let _ = out.write_all(&bytes).and_then(|()| out.flush());
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

/// `receive-bundle RUN`: stdin into a new run, started by its unit; prints the commit that came in.
fn receive_cmd(home: &Path, run: &str) -> std::io::Result<Vec<u8>> {
    let input = crate::remote_run::read_input(std::io::stdin().lock()).map_err(std::io::Error::other)?;
    let ledger = cordata_quota::Ledger::open_default(Vec::new()).map_err(|e| std::io::Error::other(format!("cannot open the ledger: {e}")))?;
    let commit = crate::remote_run::receive(home, ledger.store(), run, &input, &crate::remote_run::start_unit).map_err(std::io::Error::other)?;
    Ok(format!("{commit}\n").into_bytes())
}

/// The box's bare mirror of the project (one per box for now).
pub fn mirror(home: &Path) -> std::path::PathBuf {
    home.join("remote").join("mirror.git")
}

/// The step the run is waiting on and its ask id: the newest `needs_you` in its events with no `answered` after it,
/// and whose wait has not run out (a timed-out question is closed: its answer would land on the next one).
fn waiting_step(events: &Path) -> Option<(String, String)> {
    let (waiting, until) = waiting_with_until(events)?;
    let now = harness_checkpoints::now();
    until.is_none_or(|u| u > now).then_some(waiting)
}

fn waiting_with_until(events: &Path) -> Option<((String, String), Option<f64>)> {
    let mut until: Option<f64> = None;
    let text = std::fs::read_to_string(events).ok()?;
    let mut waiting: Option<(String, String)> = None;
    for line in text.lines() {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        let step = event.get("step_id").and_then(serde_json::Value::as_str).map(str::to_owned);
        match event.get("kind").and_then(serde_json::Value::as_str) {
            Some("needs_you") => {
                let ask = event.get("ask_id").and_then(serde_json::Value::as_str).map(str::to_owned);
                waiting = step.zip(ask);
                until = event.get("until").and_then(serde_json::Value::as_f64);
            }
            Some("answered") if step.is_some() && step == waiting.as_ref().map(|w| w.0.clone()) => waiting = None,
            _ => {}
        }
    }
    waiting.map(|w| (w, until))
}

/// Spend an ask id: one file per id in the run's folder, created only if it does not exist (`O_EXCL`), so an id
/// answers once even when two answers arrive together.
fn spend(run_dir: &Path, ask: &str) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let dir = run_dir.join("asks");
    std::fs::create_dir_all(&dir)?;
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(dir.join(ask)).map(drop)
}

fn unspend(run_dir: &Path, ask: &str) {
    let _ = std::fs::remove_file(run_dir.join("asks").join(ask));
}
