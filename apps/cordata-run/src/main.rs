use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use cordata_run::cli::{self, RunArgs};
use cordata_run::{detach, show};

#[derive(Parser)]
#[command(
    name = "cordata-run",
    about = "run, inspect and resume orchestrated coding tasks (native)"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// run an orchestrated coding task
    Run {
        /// task goal / instructions
        goal: String,
        /// the project to work in (default: the current directory)
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// comma-separated: claude_code, antigravity, ollama (default: orchestrator.workers)
        #[arg(long)]
        workers: Option<String>,
        /// how workers are picked: off (fixed order), shadow (learn, do not act), live (learned policy), auto (live once it has earned it)
        #[arg(long, value_parser = ["off", "shadow", "live", "auto"])]
        dispatch: Option<String>,
        /// let the coding CLIs reach the network directly (still sandboxed); needed unless vault or orchestrator.egress is set
        #[arg(long)]
        allow_direct: bool,
        /// spend cap for this run in dollars (default: orchestrator.maxUsd, 2)
        #[arg(long)]
        max_usd: Option<f64>,
        /// most conformance rounds before the run replans or stops
        #[arg(long)]
        max_rounds: Option<i64>,
        /// most steps worked at once
        #[arg(long)]
        max_parallel: Option<usize>,
        /// skip the second-family review of each step
        #[arg(long)]
        no_harden: bool,
        /// stop after planning and show what the plan expects to build; `cordata resume <id>` then builds it
        #[arg(long)]
        review_plan: bool,
        /// skip the research brief before planning
        #[arg(long)]
        no_research: bool,
        /// write a research brief before planning (the default)
        #[arg(long)]
        research: bool,
        /// skip the check that the result does what the plan said
        #[arg(long)]
        no_conformance: bool,
        /// skip the planner audit of the result against its plan
        #[arg(long)]
        no_tier2: bool,
        /// skip the build check after each step
        #[arg(long)]
        no_step_check: bool,
        /// skip the model screen of the audit's commands (the pattern guard still runs)
        #[arg(long)]
        no_screen: bool,
        /// print each event as one JSON line instead of sentences
        #[arg(long)]
        json: bool,
        /// use this id instead of a new one (letters, digits, '-' and '_')
        #[arg(long, value_parser = run_id_arg)]
        run_id: Option<String>,
        /// the chat session this run belongs to
        #[arg(long)]
        session_id: Option<String>,
        /// how the result ends: "all" (done, changes in the working tree) or "review" (to_review: `cordata review <id>`, then land or reject)
        #[arg(long, value_parser = ["all", "review"])]
        land: Option<String>,
        /// detach run into background session (setsid) so it survives terminal closure
        #[arg(long)]
        detach: bool,
        /// run on a box instead (default name `box`): the project goes over as a git bundle; `cordata remote pull` brings the result back
        #[arg(long, value_name = "BOX", num_args = 0..=1, default_missing_value = "box")]
        remote: Option<String>,
    },
    /// pool headroom, recent runs and handoffs
    Status {
        #[arg(long)]
        json: bool,
        /// read each pool's signal now (`agy usage`, the Ollama balance) and record it first
        #[arg(long)]
        live: bool,
    },
    /// show one run's plan, history, audit, or a step's live tape
    Show {
        #[arg(value_parser = run_id_arg)]
        run_id: String,
        #[arg(long)]
        json: bool,
        /// step id to inspect its live activity / tape
        #[arg(long)]
        step: Option<String>,
        /// attempt number (defaults to latest)
        #[arg(long)]
        attempt: Option<usize>,
        /// tail / follow the step tape live
        #[arg(long)]
        follow: bool,
        /// show timeline waterfall of GenAI spans
        #[arg(long)]
        timeline: bool,
    },
    /// a finished run for review: what it changed (diff), each step's worker and result, failing checks, cost
    Review {
        #[arg(value_parser = run_id_arg)]
        run_id: String,
        /// the summary and the diffstat only, not the diff
        #[arg(long)]
        stat: bool,
    },
    /// commit what a done or to_review run changed in its plan's files, as "cordata: <goal>"
    Land {
        #[arg(value_parser = run_id_arg)]
        run_id: String,
    },
    /// put the files a run changed in its plan's scope back as they were before it (the run ends cancelled)
    Reject {
        #[arg(value_parser = run_id_arg)]
        run_id: String,
        /// undo the last reject: put the run's files back as they were before it
        #[arg(long)]
        undo: bool,
    },
    /// one run as a team: lanes, members, posts, waits and stalls, from its plan and events
    Board {
        #[arg(value_parser = run_id_arg)]
        run_id: String,
        /// replay: the board as it stood at this event seq
        #[arg(long)]
        upto: Option<u64>,
        #[arg(long)]
        json: bool,
    },
    /// continue a paused or interrupted run
    Resume {
        #[arg(value_parser = run_id_arg)]
        run_id: String,
        /// worker families to use (comma-separated; defaults to orchestrator.workers)
        #[arg(long, value_name = "FAMILIES")]
        workers: Option<String>,
        #[arg(long)]
        allow_direct: bool,
        #[arg(long)]
        max_usd: Option<f64>,
        /// continue even when the settings now turn off a safety guard the run was started with
        #[arg(long)]
        allow_weaker_guards: bool,
        /// words for the next step, added to its task (what a person says when they hold a handoff)
        #[arg(long, value_name = "TEXT")]
        direction: Option<String>,
        /// run this step again (even a completed one) with its worker and acceptance checks; --direction then goes on it
        #[arg(long, value_name = "STEP_ID")]
        redo_step: Option<String>,
        #[arg(long)]
        json: bool,
        /// started by its systemd unit: say READY=1 and WATCHDOG=1 to $NOTIFY_SOCKET while resuming (remote box)
        #[arg(long)]
        foreground: bool,
    },
    /// the login shell of a box: runs only status, show, attach, board, answer, pause, stop, pull and receive-bundle (`ssh box -- …`)
    #[command(name = "serve-ssh", hide = true)]
    ServeSsh {
        #[arg(short = 'c')]
        command: Option<String>,
    },
    /// a box's idle rule: exit 0 when nothing has kept the box up for --idle-min minutes (the root timer then stops it)
    #[command(name = "idle-check", hide = true)]
    IdleCheck {
        #[arg(long, default_value_t = 15)]
        idle_min: u32,
        #[arg(long, default_value_t = 30)]
        parked_min: u32,
        /// only decide (the timer's form); the check never stops anything itself
        #[arg(long)]
        decide_only: bool,
    },
    /// write a box's systemd units (first boot, as root, into the given folders)
    #[command(name = "install-box", hide = true)]
    InstallBox {
        #[arg(long, default_value_t = 15)]
        idle_min: u32,
        #[arg(long)]
        system_dir: PathBuf,
        #[arg(long)]
        user_dir: PathBuf,
        #[arg(long, default_value = "/usr/local/bin/cordata-run")]
        cordata_run: String,
    },
    /// pause a running run at its next safe point
    Pause {
        #[arg(value_parser = run_id_arg)]
        run_id: String,
    },
    /// stop (cancel) a running run cleanly
    Stop {
        #[arg(value_parser = run_id_arg)]
        run_id: String,
    },
    /// answer a question that a blocked step is waiting on
    Answer {
        #[arg(value_parser = run_id_arg)]
        run_id: String,
        /// your answer text
        text: String,
    },
    /// follow a detached run's output until it stops
    Attach {
        #[arg(value_parser = run_id_arg)]
        run_id: String,
        /// stream live typed NDJSON protocol frames starting with Hello
        #[arg(long)]
        json: bool,
    },
    /// a Cordata box on EC2: init (cost first, then your yes), start, status, pull, destroy
    Remote {
        #[command(subcommand)]
        command: cordata_run::remote::RemoteCommand,
    },
    /// what the learning gate adopted (newest first), or `learn revert <id>` to restore its parent byte for byte
    Learn {
        #[command(subcommand)]
        command: Option<LearnCommand>,
    },
    /// carry an interactive claude session to agy or grok when its usage nears the limit (`relay install` first)
    Relay {
        #[command(subcommand)]
        command: Option<RelayCommand>,
        /// agy-claude, agy-gemini, grok or a `relay.targets` name (default: the first open pool with an installed CLI)
        #[arg(long)]
        to: Option<String>,
        /// a line for the next CLI, after Cordata's instructions
        #[arg(long)]
        note: Option<String>,
        /// a recorded session id (default: the newest one in --cwd)
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// print the brief and the command instead of starting it
        #[arg(long)]
        print: bool,
    },
    /// export a run as OpenTelemetry GenAI spans
    Export {
        #[arg(value_parser = run_id_arg)]
        run_id: String,
        #[arg(long)]
        otlp: bool,
    },
    /// propose a change to one subsystem and keep it only if it passes four checks (builds, tests pass, evaluator untouched, fitness up)
    Evolve {
        /// target subsystem to optimize (repomap, economizer, guard, custom)
        #[arg(default_value = "repomap")]
        target: String,
        /// minimum fitness improvement threshold to promote
        #[arg(long, default_value_t = 0.001, allow_hyphen_values = true)]
        threshold: f64,
        /// run gates without harvesting changes
        #[arg(long)]
        dry_run: bool,
        /// shell command that proposes a change by editing files in its cwd (the CoW sandbox, never the project)
        #[arg(long)]
        mutate: Option<String>,
        /// let a model propose the change (runs the orchestrator on the sandbox); optional direction text
        #[arg(long, num_args = 0..=1, default_missing_value = "")]
        propose: Option<String>,
        /// dollar cap for the model proposal
        #[arg(long, default_value_t = 1.0)]
        propose_usd: f64,
        /// worker families the model proposal may use, comma-separated (default: those enabled in settings)
        #[arg(long, value_name = "FAMILIES")]
        propose_workers: Option<String>,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum RelayCommand {
    /// Claude Code's statusLine command: records the usage windows and notifies at 80 % and 95 %
    Statusline,
    /// set statusLine in ~/.claude/settings.json after showing the change; the old command keeps running first
    Install {
        /// a command to run first instead of the one already there
        #[arg(long)]
        chain: Option<String>,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        print: bool,
        #[arg(long)]
        remove: bool,
    },
}

#[derive(Subcommand)]
enum LearnCommand {
    /// every adoption, newest first (the default)
    List,
    /// put an adoption's files back as they were before it
    Revert { id: String },
}

// The machine's futures borrow the SQLite-backed ledger, so they are not `Send`: a current-thread runtime.
#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    harness::policy::enforce_cordata_home();
    // As a box's login shell (R2, Q27), sshd and Tailscale SSH start this binary as `cordata-run -c COMMAND`, or as
    // `-cordata-run` for an interactive login: both go to the allowlist, before anything else is parsed.
    let argv: Vec<String> = std::env::args().collect();
    if argv.len() == 3 && argv[1] == "-c" {
        return ExitCode::from(
            u8::try_from(cordata_run::serve_ssh::serve_ssh_cmd(Some(&argv[2]))).unwrap_or(1),
        );
    }
    if argv.first().is_some_and(|a| a.starts_with('-')) {
        return ExitCode::from(
            u8::try_from(cordata_run::serve_ssh::serve_ssh_cmd(None)).unwrap_or(1),
        );
    }
    let code = match Cli::parse().command {
        Command::Run {
            remote: Some(host),
            goal,
            cwd,
            run_id,
            workers,
            dispatch,
            allow_direct,
            max_usd,
            max_rounds,
            max_parallel,
            no_harden,
            review_plan,
            no_research,
            no_conformance,
            no_tier2,
            no_step_check,
            no_screen,
            json,
            land,
            detach,
            ..
        } => {
            let ignored: Vec<&str> = [
                (workers.is_some(), "--workers"),
                (dispatch.is_some(), "--dispatch"),
                (allow_direct, "--allow-direct"),
                (max_usd.is_some(), "--max-usd"),
                (max_rounds.is_some(), "--max-rounds"),
                (max_parallel.is_some(), "--max-parallel"),
                (no_harden, "--no-harden"),
                (review_plan, "--review-plan"),
                (no_research, "--no-research"),
                (no_conformance, "--no-conformance"),
                (no_tier2, "--no-tier2"),
                (no_step_check, "--no-step-check"),
                (no_screen, "--no-screen"),
                (json, "--json"),
                (land.is_some(), "--land"),
                (detach, "--detach"),
            ]
            .into_iter()
            .filter_map(|(set, flag)| set.then_some(flag))
            .collect();
            if !ignored.is_empty() {
                eprintln!(
                    "cordata run --remote: note: {} apply to local runs only and are ignored on the box",
                    ignored.join(", ")
                );
            }
            let cwd = cwd
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let id = run_id
                .unwrap_or_else(|| format!("run-{}", cordata_orchestrator::machine::short_id()));
            match cordata_run::remote_run::send(
                &cordata_run::remote_run::Ssh::default(),
                &host,
                &cwd,
                &goal,
                &id,
            ) {
                Ok(sent) => {
                    println!("{} started on {host} from {}", sent.run, sent.commit);
                    if !sent.left_behind.is_empty() {
                        println!("  Left on this machine: {}", sent.left_behind.join(", "));
                    }
                    println!("  ssh {host} -- attach {}   watch it", sent.run);
                    println!(
                        "  cordata remote pull {} --name {host}   its result, as the branch cordata/{}",
                        sent.run, sent.run
                    );
                    0
                }
                Err(e) => {
                    eprintln!(
                        "cordata run --remote: {e} (is the box up? `cordata remote start --name {host}`)"
                    );
                    1
                }
            }
        }
        Command::Run {
            goal,
            cwd,
            workers,
            dispatch,
            allow_direct,
            max_usd,
            max_rounds,
            max_parallel,
            no_harden,
            review_plan,
            no_research,
            research,
            no_conformance,
            no_tier2,
            no_step_check,
            no_screen,
            json,
            run_id,
            session_id,
            land,
            detach,
            remote: None,
        } => {
            if detach {
                // The checks run here first, so a refusal reaches the person, not only the detached run's log.
                let mut environ = harness_security::env::vars();
                if allow_direct {
                    environ.insert("CORDATA_VAULT_DIRECT".into(), "1".into());
                }
                let project = cwd.clone().unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
                if let Err(refused) = cordata_run::preflight::check(workers.as_deref(), &cli::settings_for(&project), &environ) {
                    eprintln!("cordata run: {}", refused.reason);
                    return ExitCode::from(u8::try_from(refused.code).unwrap_or(1));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::process::CommandExt;
                    let exe =
                        std::env::current_exe().unwrap_or_else(|_| PathBuf::from("cordata-run"));
                    let mut cmd = std::process::Command::new(exe);
                    harness_security::env::for_child(&mut cmd);
                    // The run needs a known id before it starts, or the person cannot find it again.
                    let id = run_id.clone().unwrap_or_else(|| {
                        format!("run-{}", cordata_orchestrator::machine::short_id())
                    });
                    let args: Vec<String> = std::env::args().skip(1).collect();
                    cmd.args(detach::reexec_args(
                        &args,
                        run_id.is_none().then_some(id.as_str()),
                    ));
                    let home = cli::cordata_home(&harness_security::env::vars());
                    let log = detach::log_path(&home, &id);
                    let log_file = log
                        .parent()
                        .and_then(|dir| std::fs::create_dir_all(dir).ok())
                        .and_then(|()| std::fs::File::create(&log).ok());
                    unsafe {
                        cmd.pre_exec(|| {
                            libc::setsid();
                            Ok(())
                        });
                    }
                    cmd.env(detach::DETACHED_ENV, "1");
                    cmd.stdin(std::process::Stdio::null());
                    match log_file.and_then(|f| f.try_clone().ok().map(|g| (f, g))) {
                        Some((out, err)) => {
                            cmd.stdout(out);
                            cmd.stderr(err);
                        }
                        None => {
                            cmd.stdout(std::process::Stdio::null());
                            cmd.stderr(std::process::Stdio::null());
                        }
                    }
                    match cmd.spawn() {
                        Ok(child) => {
                            detach::keep_awake(child.id());
                            println!("Detached run {id} started with PID {}", child.id());
                            println!(
                                "  cordata attach {id}   watch it; a notification says when it finishes or needs you"
                            );
                            println!("  log: {}", log.display());
                            return ExitCode::from(0);
                        }
                        Err(e) => {
                            eprintln!("Failed to spawn detached run: {e}");
                            return ExitCode::from(1);
                        }
                    }
                }
            }
            let cwd = cwd
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            cli::run(RunArgs {
                goal,
                cwd,
                workers,
                dispatch,
                allow_direct,
                max_usd,
                max_rounds,
                max_parallel,
                no_harden,
                review_plan,
                no_research,
                research,
                no_conformance,
                no_tier2,
                no_step_check,
                no_screen,
                json,
                run_id,
                session_id,
                land,
                detach,
            })
            .await
        }
        Command::Status { json, live } => cli::status_cmd(json, live),
        Command::Show {
            run_id,
            json,
            step,
            attempt,
            follow,
            timeline,
        } => show::show_cmd(&run_id, json, step.as_deref(), attempt, follow, timeline),
        Command::Attach { run_id, json } => {
            if json {
                detach::attach_json(&run_id).await
            } else {
                detach::attach(&run_id)
            }
        }
        Command::Relay { command, to, note, session, cwd, print } => {
            // Only an absolute home: a relative `.cordata` would be the repository's, and the status line runs its
            // chained command on every Claude update.
            let Some(home) = harness_security::env::cordata_home().filter(|h| h.is_absolute()) else {
                if !matches!(command, Some(RelayCommand::Statusline)) {
                    eprintln!("cordata relay: no home folder (HOME is not set)");
                }
                return ExitCode::from(1);
            };
            match command {
                Some(RelayCommand::Statusline) => cordata_run::relay::statusline::main(&home),
                Some(RelayCommand::Install { chain, yes, print, remove }) => {
                    cordata_run::relay::install::main(&home, cordata_run::relay::install::Options { chain, yes, print, remove })
                }
                None => {
                    let cwd = cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
                    cordata_run::relay::handoff::main(&home, cordata_run::relay::handoff::Options { cwd, session, to, note, print })
                }
            }
        }
        Command::Learn { command } => cordata_run::learn::learn_cmd(match &command {
            Some(LearnCommand::Revert { id }) => Some(id.as_str()),
            Some(LearnCommand::List) | None => None,
        }),
        Command::Remote { command } => cordata_run::remote::remote_cmd(command).await,
        Command::Export { run_id, otlp } => show::export_cmd(&run_id, otlp),
        Command::Board { run_id, upto, json } => cordata_run::board::board_cmd(&run_id, upto, json),
        Command::Review { run_id, stat } => cordata_run::review::review_cmd(&run_id, stat),
        Command::Land { run_id } => cordata_run::review::land_cmd(&run_id),
        Command::Reject { run_id, undo } => cordata_run::review::reject_cmd(&run_id, undo),
        Command::Resume {
            run_id,
            workers,
            allow_direct,
            max_usd,
            allow_weaker_guards,
            direction,
            redo_step,
            json,
            foreground,
        } => {
            if foreground && let Some(socket) = remote_ssh::notify::socket_from_env() {
                // READY means the process is up with valid arguments; a run that fails to load exits non-zero, which
                // systemd sees and restarts.
                let _ = remote_ssh::notify::ready(&socket);
                if let Some(every) = remote_ssh::notify::watchdog_every() {
                    // The watchdog catches a hung runtime, not a quiet worker: a task on the run's own runtime beats a
                    // heartbeat, and a separate thread says WATCHDOG=1 only while that heartbeat is fresh.
                    let beat = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
                    let start = std::time::Instant::now();
                    let beater = beat.clone();
                    tokio::spawn(async move {
                        let mut tick =
                            tokio::time::interval(std::time::Duration::from_secs(5).min(every));
                        loop {
                            tick.tick().await;
                            beater.store(
                                start.elapsed().as_millis() as u64,
                                std::sync::atomic::Ordering::Relaxed,
                            );
                        }
                    });
                    std::thread::spawn(move || {
                        loop {
                            std::thread::sleep(every);
                            let age = start.elapsed().as_millis() as u64
                                - beat.load(std::sync::atomic::Ordering::Relaxed);
                            if age < every.as_millis() as u64 + 5_000 {
                                let _ = remote_ssh::notify::alive(&socket);
                            }
                        }
                    });
                }
            }
            cli::resume(
                &run_id,
                workers,
                allow_direct,
                max_usd,
                allow_weaker_guards,
                direction,
                redo_step,
                json,
                foreground,
            )
            .await
        }
        Command::ServeSsh { command } => cordata_run::serve_ssh::serve_ssh_cmd(command.as_deref()),
        Command::IdleCheck {
            idle_min,
            parked_min,
            decide_only: _,
        } => cordata_run::idle::idle_check_cmd(cordata_run::idle::IdleConfig {
            idle_min: f64::from(idle_min),
            parked_min: f64::from(parked_min),
        }),
        Command::InstallBox {
            idle_min,
            system_dir,
            user_dir,
            cordata_run,
        } => cordata_run::idle::install_box_cmd(idle_min, &system_dir, &user_dir, &cordata_run),
        Command::Pause { run_id } => control_cmd(&run_id, "pause"),
        Command::Stop { run_id } => control_cmd(&run_id, "cancel"),
        Command::Answer { run_id, text } => {
            cli::resume(
                &run_id,
                None,
                false,
                None,
                false,
                Some(text),
                None,
                false,
                false,
            )
            .await
        }
        Command::Evolve {
            target,
            threshold,
            dry_run,
            mutate,
            propose,
            propose_usd,
            propose_workers,
            cwd,
            json,
        } => show::evolve_cmd(
            &target,
            threshold,
            dry_run,
            json,
            cwd,
            mutate,
            propose,
            propose_usd,
            propose_workers,
        ),
    };
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

/// A run id names a directory under `~/.cordata/orchestrator`: letters, digits, `-` and `_` only, so it cannot
/// point anywhere else.
fn run_id_arg(id: &str) -> Result<String, String> {
    if cordata_run::serve_ssh::valid_run_id(id) {
        Ok(id.to_owned())
    } else {
        Err("a run id uses only letters, digits, '-' and '_'".into())
    }
}

/// `cordata pause|stop RUN`: one control line for a run that exists and has not ended. A typo writes nothing (no new
/// run folder), and a finished run says so instead of reporting a request nobody will read.
fn control_cmd(run_id: &str, kind: &str) -> i32 {
    let verb = if kind == "pause" { "pause" } else { "stop" };
    let ledger = match cordata_quota::Ledger::open_default(Vec::new()) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cordata {verb}: cannot open the ledger: {e}");
            return 2;
        }
    };
    let Some(record) = cordata_orchestrator::machine::load(ledger.store(), run_id) else {
        eprintln!("cordata {verb}: no run {run_id}");
        return 2;
    };
    if cordata_orchestrator::machine::TERMINAL.contains(&record.state.as_str()) {
        eprintln!(
            "cordata {verb}: {run_id} has already ended ({})",
            record.state
        );
        return 1;
    }
    let home = cli::cordata_home(&harness_security::env::vars());
    let dir = cordata_orchestrator::machine::artifacts_dir(&home, run_id);
    match cordata_run::controls::request(&dir, kind, false, false, "cli") {
        Ok(()) => {
            println!("{verb} requested for {run_id}");
            0
        }
        Err(e) => {
            eprintln!("cordata {verb}: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `/run` passes the goal after `--` (B6): a goal that starts with `-` is the goal, not a flag.
    #[test]
    fn a_goal_after_the_separator_is_never_a_flag() {
        let cli = Cli::try_parse_from([
            "cordata-run",
            "run",
            "--detach",
            "--cwd",
            "/p",
            "--",
            "--publish $(id)",
        ])
        .expect("parses");
        let Command::Run {
            goal, cwd, detach, ..
        } = cli.command
        else {
            panic!("a run")
        };
        assert_eq!(
            (goal.as_str(), cwd.as_deref(), detach),
            ("--publish $(id)", Some(std::path::Path::new("/p")), true)
        );
    }
}
