//! `cordata-run serve-ssh -c COMMAND` (harness RFC R2, R-08, Q27): the login shell of uid `cordata` on a box, so
//! `ssh box -- COMMAND` can run only these, and never through a shell:
//!
//! | command                | runs                                        |
//! |------------------------|---------------------------------------------|
//! | `status [--json]`      | `cordata-run status --json`                 |
//! | `show RUN [--json]`    | `cordata-run show RUN [--json]`             |
//! | `attach RUN [--json]`  | `cordata-run attach RUN [--json]`           |
//! | `answer RUN TEXT…`     | an `answer` line for the step waiting on you |
//! | `pause RUN`            | a `pause` line in the run's control file    |
//! | `stop RUN`             | a `cancel` line in the run's control file   |
//! | `pull RUN`             | the run's published ref, as a git bundle    |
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
    /// The person's answer, as typed, for the step the run is waiting on.
    Answer { run: String, text: String },
}

const MAX_COMMAND: usize = 4096;

fn plain(word: &str) -> bool {
    remote_ssh::valid_word(word)
}

fn run_id(word: &str) -> Result<String, String> {
    let ok = (1..=128).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok { Ok(word.to_owned()) } else { Err(format!("not a run id: {word:?}")) }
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
    let Some((&verb, rest)) = words.split_first() else { return Err("no command: this login runs only status, show, attach, answer, pause, stop and pull".into()) };
    if verb == "answer" {
        let (Some(id), Some(_)) = (rest.first(), rest.get(1)) else { return Err("answer RUN TEXT".into()) };
        let id = run_id(id)?;
        // The text is everything after the run id, as typed: one argument, never parsed.
        let after_verb = command.trim_start().splitn(2, "answer").nth(1).unwrap_or_default().trim_start();
        let text = after_verb.splitn(2, ' ').nth(1).unwrap_or_default().trim();
        return Ok(Allowed::Answer { run: id, text: text.to_owned() });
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
        (verb @ ("show" | "attach"), [id, extra @ ..]) => {
            let mut argv = vec![verb.to_owned(), run_id(id)?];
            if json(extra)? {
                argv.push("--json".into());
            }
            Ok(Allowed::Run(argv))
        }
        ("pause", [id]) => Ok(Allowed::Pause(run_id(id)?)),
        ("stop", [id]) => Ok(Allowed::Stop(run_id(id)?)),
        ("pull", [id]) => Ok(Allowed::Pull(run_id(id)?)),
        _ => Err(format!("not allowed here: {verb} (this login runs only status, show, attach, answer, pause, stop and pull)")),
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
            eprintln!("refused: this login has no shell; run status, show, attach, answer, pause, stop or pull");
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
        Allowed::Answer { run, text } => match waiting_step(&crate::display::events_path(&home, &run)) {
            Some(step) => crate::controls::answer(&run_dir(&run), &step, &text, &sender()).map(|()| Vec::new()),
            None => Err(std::io::Error::other(format!("{run} is not waiting on an answer"))),
        },
        Allowed::Pull(id) => remote_ssh::bundle::pull(&mirror(&home), &id).map_err(|e| std::io::Error::other(e.to_string())),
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

/// The box's bare mirror of the project (one per box for now).
pub fn mirror(home: &Path) -> std::path::PathBuf {
    home.join("remote").join("mirror.git")
}

/// The step the run is waiting on: the newest `needs_you` in its events with no `answered` after it.
fn waiting_step(events: &Path) -> Option<String> {
    let text = std::fs::read_to_string(events).ok()?;
    let mut waiting: Option<String> = None;
    for line in text.lines() {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        let step = event.get("step_id").and_then(serde_json::Value::as_str).map(str::to_owned);
        match event.get("kind").and_then(serde_json::Value::as_str) {
            Some("needs_you") => waiting = step,
            Some("answered") if step == waiting => waiting = None,
            _ => {}
        }
    }
    waiting
}
