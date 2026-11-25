//! R2 gate (R-08): `cordata-run serve-ssh -c COMMAND`, a box's login shell, runs only status, show, attach, board,
//! answer, pause, stop and pull, never through a shell, and refuses everything else with nothing run or written.

use std::path::Path;
use std::process::{Command, Output};

use cordata_run::serve_ssh::{Allowed, parse};

const ASK: &str = "ask-0123456789abcdef";

fn serve(home: &Path, command: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cordata-run"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home.parent().unwrap())
        .env("CORDATA_HOME", home)
        .env("USER", "cordata")
        .env("SSH_CONNECTION", "100.64.0.7 52000 100.64.0.1 22")
        .current_dir(home.parent().unwrap())
        .args(["serve-ssh", "-c", command])
        .output()
        .unwrap()
}

fn files_under(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p.strip_prefix(dir).unwrap().display().to_string());
            }
        }
    }
    out.sort();
    out
}

#[test]
fn the_seven_commands_map_to_fixed_argument_vectors() {
    let run = |argv: &[&str]| Allowed::Run(argv.iter().map(|s| (*s).to_owned()).collect());
    assert_eq!(parse("status --json"), Ok(run(&["status", "--json"])));
    assert_eq!(parse("cordata-run status"), Ok(run(&["status", "--json"])));
    assert_eq!(parse("show r-1 --json"), Ok(run(&["show", "r-1", "--json"])));
    assert_eq!(parse("attach r-1"), Ok(run(&["attach", "r-1"])));
    assert_eq!(parse("board r-1 --json"), Ok(run(&["board", "r-1", "--json"])));
    assert!(parse("board r-1 --upto 3").is_err() && parse("board ../x").is_err(), "board takes a run id and --json only");
    assert_eq!(parse("pause r-1"), Ok(Allowed::Pause("r-1".into())));
    assert_eq!(parse("stop r-1"), Ok(Allowed::Stop("r-1".into())));
    assert_eq!(parse("pull r-1"), Ok(Allowed::Pull("r-1".into())));
    assert_eq!(parse("receive-bundle r-1"), Ok(Allowed::Receive("r-1".into())));
    assert!(parse("receive-bundle r-1 extra").is_err() && parse("receive-bundle ../x").is_err(), "one plain run id, nothing else");
    // The answer's text is one value, as typed: `;`, `$()`, quotes and a leading `--` are words for the step.
    let answer = |text: &str| Ok(Allowed::Answer { run: "r-1".into(), ask: ASK.into(), text: text.into() });
    assert_eq!(parse(&format!("answer r-1 {ASK} keep the old name; $(id) 'yes'")), answer("keep the old name; $(id) 'yes'"));
    assert_eq!(parse(&format!("answer r-1 {ASK} --help")), answer("--help"));
    assert!(parse("answer r-1 keep it").is_err(), "an answer quotes the ask id");
    assert_eq!(parse(&format!("answer  r-1   {ASK}   keep it")), answer("keep it"), "spacing never moves the ask id into the text");
}

#[test]
fn everything_else_is_refused() {
    for command in [
        "", "bash", "sh -c id", "run goal", "resume r-1", "export r-1", "evolve", "serve-ssh -c status", "status; rm -rf /",
        "status && id", "status | sh", "show $(id)", "show `id`", "show ../etc", "show r-1 --step s1", "attach r-1 | sh",
        "pause r-1 now", "pause", "stop", "answer r-1", "answer ../x ask-0123456789abcdef hi", "answer r-1 ask-xyz hi", "status\nid", "status --workers=x",
        &"status ".repeat(1000),
    ] {
        assert!(parse(command).is_err(), "{command:?} should be refused");
    }
}

#[test]
fn the_binary_runs_what_is_allowed_records_who_and_refuses_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(home.join("orchestrator/r-1")).unwrap();

    let status = serve(&home, "status --json");
    assert!(status.status.success(), "{}", String::from_utf8_lossy(&status.stderr));
    assert!(serde_json::from_slice::<serde_json::Value>(&status.stdout).is_ok(), "status prints JSON");

    let before = files_under(&home);
    for command in ["bash", "run 'rm -rf ~'", "status; touch pwned", "show $(touch pwned)"] {
        let out = serve(&home, command);
        assert_eq!(out.status.code(), Some(126), "{command:?}");
        assert!(String::from_utf8_lossy(&out.stderr).starts_with("refused:"));
    }
    assert_eq!(files_under(&home), before, "a refused command writes nothing");
    assert!(!dir.path().join("pwned").exists());

    assert!(serve(&home, "pause r-1").status.success());
    assert!(serve(&home, "stop r-1").status.success());
    let control = std::fs::read_to_string(home.join("orchestrator/r-1/control.ndjson")).unwrap();
    let lines: Vec<serde_json::Value> = control.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.len(), 2);
    assert!(control.contains("pause") && control.contains("cancel"));
    assert!(control.matches("ssh:cordata@100.64.0.7").count() == 2, "who sent it is recorded: {control}");
}

/// As the login shell the binary is started as `cordata-run -c COMMAND`, with no `serve-ssh` word.
#[test]
fn the_login_shell_form_reaches_the_allowlist() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let login = |command: &str| {
        Command::new(env!("CARGO_BIN_EXE_cordata-run"))
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", dir.path())
            .env("CORDATA_HOME", &home)
            .args(["-c", command])
            .output()
            .unwrap()
    };
    let ok = login("status --json");
    assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));
    assert_eq!(login("bash").status.code(), Some(126));
    assert_eq!(login("run goal").status.code(), Some(126));
}

/// An answer goes to the step that waits, as a recorded control line; a run that does not exist gets nothing written.
#[test]
fn an_answer_is_recorded_for_the_waiting_step_and_unknown_runs_get_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let run = home.join("orchestrator/r-1");
    std::fs::create_dir_all(&run).unwrap();
    std::fs::write(run.join("events.ndjson"), format!("{{\"kind\":\"needs_you\",\"run_id\":\"r-1\",\"step_id\":\"s3\",\"question\":\"which name?\",\"ask_id\":\"{ASK}\"}}\n")).unwrap();
    assert!(!serve(&home, "answer r-1 ask-ffffffffffffffff yes").status.success(), "another question's id");
    let out = serve(&home, &format!("answer r-1 {ASK} --keep the old one"));
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let control = std::fs::read_to_string(run.join("control.ndjson")).unwrap();
    assert!(control.contains("s3") && control.contains("--keep the old one") && control.contains("ssh:cordata@100.64.0.7"), "{control}");
    assert!(!serve(&home, &format!("answer r-1 {ASK} again")).status.success(), "an ask id answers once");
    assert_eq!(std::fs::read_to_string(run.join("control.ndjson")).unwrap(), control, "the second answer wrote nothing");

    let before = files_under(&home);
    for command in ["pause r-9", "stop r-9", "answer r-9 ask-0123456789abcdef yes"] {
        assert!(!serve(&home, command).status.success(), "{command}");
    }
    assert_eq!(files_under(&home), before, "nothing written for a run that does not exist");
    std::fs::write(run.join("events.ndjson"), "").unwrap();
    assert!(!serve(&home, &format!("answer r-1 {ASK} yes")).status.success(), "nothing is waiting");
}

/// A question whose wait ran out is closed: its ask id answers nothing (its answer would land on the next question).
#[test]
fn a_timed_out_question_takes_no_answer() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let run = home.join("orchestrator/r-1");
    std::fs::create_dir_all(&run).unwrap();
    std::fs::write(run.join("events.ndjson"), format!("{{\"kind\":\"needs_you\",\"run_id\":\"r-1\",\"step_id\":\"s3\",\"ask_id\":\"{ASK}\",\"until\":1000.0}}\n")).unwrap();
    assert!(!serve(&home, &format!("answer r-1 {ASK} too late")).status.success());
    assert!(!run.join("control.ndjson").exists(), "nothing written for a closed question");
}
