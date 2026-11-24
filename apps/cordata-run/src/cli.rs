//! Thin CLI run/resume/status orchestration driving [`harness_orchestra::start`] (`RunHandle`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cordata_doctor::Settings;
use cordata_orchestrator::audit::{AuditEnv, PatternGuard};
use cordata_orchestrator::bandit::Bandit;
use cordata_orchestrator::checkpoints::GitCheckpoints;
use cordata_orchestrator::dispatch::Mode;
use cordata_orchestrator::machine::{self, Machine, RunConfig, RunRecord, World};
use cordata_orchestrator::plan::Plan;
use cordata_orchestrator::research::FileResearch;
use cordata_orchestrator::synthesizer::{CowIsolation, FileSynthesis};
use cordata_quota::Ledger;
use futures::StreamExt;
use harness_checkpoints::Store;
use harness_orchestra::{CombinedControls, RunHandle};
use serde_json::Value;

use crate::config;
use crate::controls::{self, FileControls};
use crate::direction::{apply_direction_to, live_parked_step, reopen_step};
use crate::display::{append_event, events_path, print_run_event};
use crate::roster::{LearnedRoster, bandit_path};
use crate::status;

/// Everything `run` can be told on the command line.
#[derive(Debug, Clone, Default)]
pub struct RunArgs {
    pub goal: String,
    pub cwd: PathBuf,
    pub workers: Option<String>,
    pub dispatch: Option<String>,
    pub allow_direct: bool,
    pub max_usd: Option<f64>,
    pub max_rounds: Option<i64>,
    pub max_parallel: Option<usize>,
    pub no_harden: bool,
    pub review_plan: bool,
    pub no_research: bool,
    pub research: bool,
    pub no_conformance: bool,
    pub no_tier2: bool,
    pub no_step_check: bool,
    pub no_screen: bool,
    pub json: bool,
    pub run_id: Option<String>,
    pub session_id: Option<String>,
    pub land: Option<String>,
    pub detach: bool,
}

/// Exit status of `run`/`resume` when no worker can run (`EX_CONFIG`): nothing has been done at that point.
pub const NO_NATIVE_WORKER: i32 = 78;

/// Exit status of `run`/`resume` when the coding CLIs have no egress (no vault, no `--allow-direct`): also `EX_CONFIG`.
pub const NO_EGRESS: i32 = 78;

/// An active run started via [`harness_orchestra::start`].
pub struct StartedRun {
    pub run_id: String,
    pub handle: RunHandle,
    pub events_file: PathBuf,
    record_rx: tokio::sync::oneshot::Receiver<RunRecord>,
    interrupt_tx: Option<tokio::sync::oneshot::Sender<()>>,
    ledger: Arc<Ledger>,
    checkpoints: Arc<GitCheckpoints>,
    home: PathBuf,
    started: std::time::Instant,
}

impl StartedRun {
    /// Drives the run's event stream to completion, recording `events.ndjson` and printing terminal output.
    pub async fn finish_stream(mut self, as_json: bool, write_receipt: bool) -> i32 {
        let mut last_usage = String::new();
        let mut ctrl_c = std::pin::pin!(tokio::signal::ctrl_c());
        let mut interrupted = false;
        loop {
            tokio::select! {
                ev = self.handle.events.next() => match ev {
                    Some(event) => {
                        append_event(&self.events_file, &event);
                        print_run_event(as_json, &mut last_usage, &event);
                    }
                    None => break,
                },
                _ = &mut ctrl_c, if !interrupted => {
                    interrupted = true;
                    if let Some(tx) = self.interrupt_tx.take() {
                        let _ = tx.send(());
                    }
                }
            }
        }
        let Ok(record) = self.record_rx.await else { return 1 };
        let summary = if write_receipt {
            crate::receipt::write(&self.home, &crate::receipt::build(&record, &self.ledger, self.checkpoints.as_ref(), self.started.elapsed()))
        } else {
            String::new()
        };
        finish(&record, as_json, &summary)
    }
}

fn has_native_worker(families: &[String], environ: &HashMap<String, String>) -> bool {
    config::specs(families).iter().any(|s| config::family_available(&s.candidate.family, environ))
}

pub fn cordata_home(environ: &HashMap<String, String>) -> PathBuf {
    environ.get("CORDATA_HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(environ.get("HOME").cloned().unwrap_or_default()).join(".cordata"))
}

pub fn settings_for(cwd: &Path) -> Settings {
    Settings::load(cwd)
}

fn open_ledger(settings: &Settings) -> Result<Ledger, String> {
    Ledger::open_default(config::pools(settings)).map_err(|e| format!("cannot open the ledger: {e}"))
}

pub fn run_args_to_config(args: &RunArgs, base: RunConfig) -> RunConfig {
    let mut c = base;
    if let Some(v) = args.max_usd { c.max_usd = v; }
    c.harden &= !args.no_harden;
    c.review_plan |= args.review_plan;
    c.tier2 &= !args.no_tier2;
    c.step_check &= !args.no_step_check;
    c.screen &= !args.no_screen;
    if let Some(v) = args.max_rounds { c.max_rounds = v.max(0); }
    if let Some(v) = args.max_parallel { c.max_parallel = v.max(1); }
    c.conformance &= !args.no_conformance;
    if args.no_research { c.research = false; }
    if args.research { c.research = true; }
    if let Some(v) = &args.land { c.land = v.clone(); }
    c
}

fn logged_outcomes(ledger: &Ledger) -> Vec<cordata_orchestrator::dispatch::Logged> {
    let mut rows: Vec<cordata_orchestrator::dispatch::Logged> = ledger
        .store()
        .recent_events("orch_outcome", 2000)
        .iter()
        .filter_map(|e| {
            let p = e.get("payload").unwrap_or(e);
            Some(cordata_orchestrator::dispatch::Logged {
                role: p.get("role")?.as_str()?.to_owned(),
                task_class: p.get("task_class").and_then(Value::as_str).unwrap_or("").to_owned(),
                arm: p.get("arm")?.as_str()?.to_owned(),
                ok: p.get("ok").and_then(Value::as_bool).unwrap_or(false),
                cost: p.get("cost").and_then(Value::as_f64).unwrap_or(0.0),
            })
        })
        .collect();
    rows.reverse();
    rows
}

fn mode_of(name: &str, notes: &mut Vec<String>) -> Mode {
    match name {
        "off" => Mode::Off,
        "live" => Mode::Live,
        "shadow" => Mode::Shadow,
        other => {
            notes.push(format!("dispatch mode '{other}' is not available natively; using shadow"));
            Mode::Shadow
        }
    }
}

fn finish(record: &RunRecord, as_json: bool, receipt: &str) -> i32 {
    crate::detach::announce(&record.run_id, &record.state);
    if !as_json {
        let held = record.history.last().and_then(|h| h.get("reason")).and_then(Value::as_str) == Some("plan_review");
        if let (true, Some(plan)) = (held && record.state == "paused", record.plan.as_ref().and_then(|p| Plan::from_json(p).ok())) {
            println!("\n{}", plan.render());
        }
        println!("\n{}: {}{}", record.run_id, record.state, if record.reason.is_empty() { String::new() } else { format!(" — {}", record.reason) });
        for w in &record.warnings {
            println!("  warning: {w}");
        }
        if !receipt.is_empty() {
            println!("{receipt}");
        }
    }
    i32::from(record.state != "done")
}

/// Starts a new orchestrated run and returns its live [`RunHandle`] wrapper.
pub fn start_run(args: RunArgs, mut environ: HashMap<String, String>) -> Result<StartedRun, i32> {
    let started = std::time::Instant::now();
    cordata_orchestrator::synthesizer::sweep(std::time::Duration::from_secs(24 * 3600), None);
    let cwd = std::fs::canonicalize(&args.cwd).unwrap_or_else(|_| args.cwd.clone());
    let settings = settings_for(&cwd);
    if args.allow_direct {
        environ.insert("CORDATA_VAULT_DIRECT".into(), "1".into());
    }
    let requested: Vec<String> = match &args.workers {
        Some(list) => list.split(',').map(|f| f.trim().to_owned()).filter(|f| config::KNOWN_FAMILIES.contains(&f.as_str())).collect(),
        None => config::enabled_families(&settings),
    };
    let mut notes = Vec::new();
    if config::setting(&settings, "orchestrator.pools").is_some() {
        let bad = cordata_quota::bad_pool_regexes(config::setting(&settings, "orchestrator.pools"));
        if !bad.is_empty() {
            notes.push(format!("orchestrator.pools: {} dropped, the regex does not compile; its models run under the default cap", bad.join(", ")));
        }
        let pooled = config::pools(&settings);
        let added: Vec<String> = cordata_quota::default_pools().into_iter().filter(|d| requested.contains(&d.family) && !pooled.iter().any(|p| p.pool_id == d.pool_id)).map(|d| d.pool_id).collect();
        if !added.is_empty() {
            notes.push(format!("orchestrator.pools does not name {}: what it leaves out runs under those default caps (pass --workers to leave a family out)", added.join(", ")));
        }
    }
    let skipped = config::unsupported(&requested);
    if !skipped.is_empty() {
        notes.push(format!("{} has no worker and is left out of this run", skipped.join(", ")));
    }
    if !has_native_worker(&requested, &environ) {
        eprintln!("cordata-run: no worker is available for {} (claude or agy must be installed)", if requested.is_empty() { "an empty roster".to_owned() } else { requested.join(", ") });
        return Err(NO_NATIVE_WORKER);
    }
    if let Err(reason) = config::egress_preflight(&settings, &environ) {
        eprintln!("cordata-run: {reason}");
        return Err(NO_EGRESS);
    }
    let ledger = Arc::new(open_ledger(&settings).map_err(|e| { eprintln!("{e}"); 2 })?);
    let home = cordata_home(&environ);
    let (specs, dropped) = config::live_specs(config::only_models(config::specs(&requested), &settings), &environ);
    notes.extend(dropped);
    let wanted = args.dispatch.clone().unwrap_or_else(|| config::setting(&settings, "orchestrator.dispatch").and_then(Value::as_str).unwrap_or("auto").to_owned());
    let mode = if wanted == "auto" {
        let (mode, note) = cordata_orchestrator::dispatch::graduate(&logged_outcomes(&ledger), &specs, config::setting_f64(&settings, "orchestrator.lambda", 0.3));
        notes.push(note);
        mode
    } else {
        mode_of(&wanted, &mut notes)
    };
    let checkpoints = Arc::new(GitCheckpoints::new(Store::new(&home)));
    let run_id = args.run_id.clone().unwrap_or_else(|| format!("run-{}", machine::short_id()));
    let events_file = events_path(&home, &run_id);
    let control_file = machine::artifacts_dir(&home, &run_id).join("control.ndjson");
    let config = run_args_to_config(&args, config::run_config(&settings));
    let workers = config::workers(&settings, &environ);
    let lam = config::setting_f64(&settings, "orchestrator.lambda", 0.3);
    let mu = config::setting_f64(&settings, "orchestrator.mu", 0.5);

    let (record_tx, record_rx) = tokio::sync::oneshot::channel();
    let (interrupt_tx, interrupt_rx) = tokio::sync::oneshot::channel();
    let (ledger_run, cp_run, home_run, run_id_run) = (ledger.clone(), checkpoints.clone(), home.clone(), run_id.clone());

    let handle = harness_orchestra::start(move |on_event, channel_controls| async move {
        let env_for_avail = environ.clone();
        let mut roster = LearnedRoster::new(
            specs, Bandit::open(&bandit_path(&home_run, &cwd)), &ledger_run, workers, mode, lam, mu,
            move |spec| config::family_available(&spec.candidate.family, &env_for_avail),
        );
        let file_controls: Arc<dyn machine::RunControls> = Arc::new(FileControls::new(Some(control_file)));
        let controls: Arc<dyn machine::RunControls> = Arc::new(CombinedControls::new(channel_controls, file_controls));
        let world = World {
            roster: &mut roster,
            runs: ledger_run.store(),
            events: ledger_run.store(),
            handoffs: ledger_run.store(),
            quota: ledger_run.as_ref(),
            checkpoints: cp_run.as_ref(),
            audit_env: AuditEnv { checkpoints: cp_run.as_ref(), guard: &PatternGuard, environ },
            research: Some(&FileResearch),
            synthesis: Some(&FileSynthesis),
            isolation: Some(Arc::new(CowIsolation::default())),
            on_event: Some(on_event),
            controls: Some(controls),
            home: home_run,
        };
        let mut machine = Machine::new(&args.goal, &cwd.to_string_lossy(), config, world, Some(run_id_run.as_str()), None, args.session_id.as_deref());
        machine.record.warnings.extend(notes);
        tokio::select! {
            _ = machine.run() => {}
            _ = interrupt_rx => machine.interrupted(),
        }
        let _ = record_tx.send(machine.record.clone());
    });

    Ok(StartedRun { run_id, handle, events_file, record_rx, interrupt_tx: Some(interrupt_tx), ledger, checkpoints, home, started })
}

pub async fn run(args: RunArgs) -> i32 {
    let as_json = args.json;
    match start_run(args, harness_security::env::vars()) {
        Ok(started) => started.finish_stream(as_json, true).await,
        Err(code) => code,
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn resume(run_id: &str, workers: Option<String>, allow_direct: bool, max_usd: Option<f64>, allow_weaker: bool, direction: Option<String>, redo_step: Option<String>, as_json: bool) -> i32 {
    let started = std::time::Instant::now();
    let mut environ: HashMap<String, String> = harness_security::env::vars();
    if allow_direct {
        environ.insert("CORDATA_VAULT_DIRECT".into(), "1".into());
    }
    let probe = match Ledger::open_default(Vec::new()) {
        Ok(l) => l,
        Err(e) => { eprintln!("cannot open the ledger: {e}"); return 2; }
    };
    let Some(mut record) = machine::load(probe.store(), run_id) else {
        eprintln!("no run {run_id}");
        return 2;
    };
    drop(probe);
    if let Some(step_id) = redo_step.as_deref() && !reopen_step(&mut record, step_id) {
        eprintln!("cordata-run: {run_id} has no step {step_id} to run again (or it was cancelled)");
        return 2;
    }
    if redo_step.is_none()
        && let Some(text) = direction.as_deref()
        && let Some(step) = live_parked_step(&record)
    {
        let home = cordata_home(&harness_security::env::vars());
        return match controls::answer(&machine::artifacts_dir(&home, run_id), &step, text.trim(), "person") {
            Ok(()) => { eprintln!("cordata-run: {run_id} is still going and step {step} is waiting; your answer was sent to it"); 0 }
            Err(e) => { eprintln!("cordata-run: cannot reach {run_id}: {e}"); 2 }
        };
    }
    if let Some(text) = direction.as_deref() && !apply_direction_to(&mut record, redo_step.as_deref(), text) {
        if direction.as_deref().is_some_and(|d| d.trim().is_empty()) {
            eprintln!("cordata-run: the direction is empty");
        } else {
            eprintln!("cordata-run: {run_id} has no planned step to give the direction to yet (it stopped before planning finished); resume without --direction and it plans first");
        }
        return 2;
    }
    let cwd = PathBuf::from(&record.cwd);
    let settings = settings_for(&cwd);
    let mut run_config = config::run_config(&settings);
    if let Some(then) = &record.config {
        (run_config.max_usd, run_config.max_rounds) = (then.max_usd, then.max_rounds);
    }
    if let Some(v) = max_usd { run_config.max_usd = v; }
    let drift = machine::config_drift(&record, &run_config);
    if !drift.weakened.is_empty() && !allow_weaker && !machine::TERMINAL.contains(&record.state.as_str()) {
        eprintln!("cordata-run: {run_id} was started with {} on and these settings turn it off. Fix the settings, or pass --allow-weaker-guards to continue anyway.", drift.weakened.join(", "));
        return 2;
    }
    let ledger = Arc::new(match open_ledger(&settings) {
        Ok(l) => l,
        Err(e) => { eprintln!("{e}"); return 2; }
    });
    let home = cordata_home(&environ);
    let families = match workers.as_deref() {
        Some(w) => w.split(',').map(str::trim).filter(|f| config::KNOWN_FAMILIES.contains(f)).map(str::to_owned).collect(),
        None => config::enabled_families(&settings),
    };
    if !machine::TERMINAL.contains(&record.state.as_str()) && !has_native_worker(&families, &environ) {
        eprintln!("cordata-run: no worker is available to resume {run_id}");
        return NO_NATIVE_WORKER;
    }
    if !machine::TERMINAL.contains(&record.state.as_str()) && let Err(reason) = config::egress_preflight(&settings, &environ) {
        eprintln!("cordata-run: {reason}");
        return NO_EGRESS;
    }
    if machine::TERMINAL.contains(&record.state.as_str()) {
        return finish(&record, as_json, "");
    }
    let (specs, _) = config::live_specs(config::only_models(config::specs(&families), &settings), &environ);
    let checkpoints = Arc::new(GitCheckpoints::new(Store::new(&home)));
    let control_file = machine::artifacts_dir(&home, run_id).join("control.ndjson");
    if control_file.exists() {
        let _ = std::fs::write(&control_file, "");
    }
    let events_file = events_path(&home, run_id);
    let workers_map = config::workers(&settings, &environ);
    let lam = config::setting_f64(&settings, "orchestrator.lambda", 0.3);
    let mu = config::setting_f64(&settings, "orchestrator.mu", 0.5);

    let (record_tx, record_rx) = tokio::sync::oneshot::channel();
    let (interrupt_tx, interrupt_rx) = tokio::sync::oneshot::channel();
    let (ledger_run, cp_run, home_run) = (ledger.clone(), checkpoints.clone(), home.clone());

    let handle = harness_orchestra::start(move |on_event, channel_controls| async move {
        let env_for_avail = environ.clone();
        let mut roster = LearnedRoster::new(
            specs, Bandit::open(&bandit_path(&home_run, &cwd)), &ledger_run, workers_map, Mode::Shadow, lam, mu,
            move |spec| config::family_available(&spec.candidate.family, &env_for_avail),
        );
        let file_controls: Arc<dyn machine::RunControls> = Arc::new(FileControls::new(Some(control_file)));
        let controls: Arc<dyn machine::RunControls> = Arc::new(CombinedControls::new(channel_controls, file_controls));
        let world = World {
            roster: &mut roster,
            runs: ledger_run.store(),
            events: ledger_run.store(),
            handoffs: ledger_run.store(),
            quota: ledger_run.as_ref(),
            checkpoints: cp_run.as_ref(),
            audit_env: AuditEnv { checkpoints: cp_run.as_ref(), guard: &PatternGuard, environ },
            research: Some(&FileResearch),
            synthesis: Some(&FileSynthesis),
            isolation: Some(Arc::new(CowIsolation::default())),
            on_event: Some(on_event),
            controls: Some(controls),
            home: home_run,
        };
        let mut machine = Machine::with_record(record, run_config, world);
        tokio::select! {
            _ = machine.run() => {}
            _ = interrupt_rx => machine.interrupted(),
        }
        let _ = record_tx.send(machine.record.clone());
    });

    StartedRun { run_id: run_id.to_owned(), handle, events_file, record_rx, interrupt_tx: Some(interrupt_tx), ledger, checkpoints, home, started }
        .finish_stream(as_json, true)
        .await
}

pub fn status_cmd(as_json: bool) -> i32 {
    let ledger = match Ledger::open_default(config::pools(&settings_for(&std::env::current_dir().unwrap_or_default()))) {
        Ok(l) => l,
        Err(e) => { eprintln!("cannot open the ledger: {e}"); return 2; }
    };
    let data = status::status_data(&ledger, 6);
    if as_json {
        println!("{}", serde_json::to_string_pretty(&data).expect("serializes"));
    } else {
        println!("{}", status::render(&data, true));
    }
    0
}
