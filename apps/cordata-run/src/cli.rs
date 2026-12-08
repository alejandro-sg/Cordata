//! Thin CLI run/resume/status orchestration driving [`harness_orchestra::start`] (`RunHandle`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cordata_doctor::Settings;
use pipeline_coding::audit::{AuditEnv, PatternGuard};
use cordata_orchestrator::bandit::Bandit;
use cordata_orchestrator::checkpoints::GitCheckpoints;
use cordata_orchestrator::dispatch::Mode;
use cordata_orchestrator::machine::{self, Machine, RunConfig, RunRecord, World};
use harness_orchestra::plan::Plan;
use pipeline_coding::research::FileResearch;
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
    /// The caller's plan (`--plan FILE`), already checked by [`load_plan`].
    pub plan_draft: Option<Value>,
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

/// Exit status of `run`/`resume` when the coding CLIs' egress rules do not load: also `EX_CONFIG`.
pub const NO_EGRESS: i32 = 78;

/// How a run is stopped from outside while it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    /// Ctrl+C: the person cancels the run where it is (its work is kept).
    Cancel,
    /// SIGTERM (a box powering off, `systemctl stop`): the run stays as last saved, not terminal, so its unit (still
    /// enabled) or `cordata resume` picks it back up.
    Leave,
}

/// What the run task does when told to stop: only a cancel moves the record.
pub(crate) fn stopped(
    machine: &mut Machine,
    stop: Result<Stop, tokio::sync::oneshot::error::RecvError>,
) {
    if stop != Ok(Stop::Leave) {
        machine.interrupted();
    }
}

/// An active run started via [`harness_orchestra::start`].
pub struct StartedRun {
    pub run_id: String,
    pub handle: RunHandle,
    pub events_file: PathBuf,
    record_rx: tokio::sync::oneshot::Receiver<RunRecord>,
    interrupt_tx: Option<tokio::sync::oneshot::Sender<Stop>>,
    ledger: Arc<Ledger>,
    checkpoints: Arc<GitCheckpoints>,
    home: PathBuf,
    started: std::time::Instant,
    runner: crate::runner::RunnerMarker,
    /// This run's egress proxies, one per CLI family, served for as long as the run is.
    _proxy: crate::egress::RunRoute,
}

impl StartedRun {
    /// Drives the run's event stream to completion, recording `events.ndjson` and printing terminal output.
    pub async fn finish_stream(self, as_json: bool, write_receipt: bool) -> i32 {
        self.finish_stream_state(as_json, write_receipt).await.0
    }

    pub(crate) async fn finish_stream_state(
        mut self,
        as_json: bool,
        write_receipt: bool,
    ) -> (i32, Option<String>) {
        let mut last_usage = String::new();
        let mut ctrl_c = std::pin::pin!(tokio::signal::ctrl_c());
        // SIGTERM (a box powering off, `systemctl stop`) leaves the run as saved, to be resumed; Ctrl+C cancels it.
        let mut term =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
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
                        let _ = tx.send(Stop::Cancel);
                    }
                }
                Some(()) = async { match term.as_mut() { Some(t) => t.recv().await, None => std::future::pending().await } }, if !interrupted => {
                    interrupted = true;
                    if let Some(tx) = self.interrupt_tx.take() {
                        let _ = tx.send(Stop::Leave);
                    }
                }
            }
        }
        let Ok(record) = self.record_rx.await else {
            return (1, None);
        };
        self.runner.finish(&record.state);
        let summary = if write_receipt {
            crate::receipt::write(
                &self.home,
                &crate::receipt::build(
                    &record,
                    &self.ledger,
                    self.checkpoints.as_ref(),
                    self.started.elapsed(),
                ),
            )
        } else {
            String::new()
        };
        let code = finish(&record, as_json, &summary);
        (code, Some(record.state))
    }
}

use crate::preflight::has_native_worker;

pub fn cordata_home(environ: &HashMap<String, String>) -> PathBuf {
    environ
        .get("CORDATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(environ.get("HOME").cloned().unwrap_or_default()).join(".cordata")
        })
}

pub fn settings_for(cwd: &Path) -> Settings {
    Settings::load(cwd)
}

fn open_ledger(settings: &Settings) -> Result<Ledger, String> {
    Ledger::open_default(config::pools(settings))
        .map_err(|e| format!("cannot open the ledger: {e}"))
}

pub fn run_args_to_config(args: &RunArgs, base: RunConfig) -> RunConfig {
    let mut c = base;
    if let Some(v) = args.max_usd {
        c.max_usd = v;
        c.max_usd_explicit = true;
    }
    c.harden &= !args.no_harden;
    c.review_plan |= args.review_plan;
    c.tier2 &= !args.no_tier2;
    c.step_check &= !args.no_step_check;
    c.screen &= !args.no_screen;
    if let Some(v) = args.max_rounds {
        c.max_rounds = v.max(0);
    }
    if let Some(v) = args.max_parallel {
        c.max_parallel = v.max(1);
    }
    c.conformance &= !args.no_conformance;
    if args.no_research {
        c.research = false;
    }
    if args.research {
        c.research = true;
    }
    if let Some(v) = &args.land {
        c.land = v.clone();
    }
    if let Some(draft) = &args.plan_draft {
        c.plan_draft = Some(draft.clone());
        c.research = false;
        c.max_replans = 0;
    }
    c
}

/// Largest plan file `--plan` reads.
const MAX_PLAN_BYTES: u64 = 1 << 20;

/// Reads and checks a plan file for `cordata run --plan`: the plan as JSON, or every reason it would be refused.
pub fn load_plan(path: &Path, project: &Path) -> Result<Value, String> {
    let size = std::fs::metadata(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?.len();
    if size > MAX_PLAN_BYTES {
        return Err(format!("{} is {size} bytes; a plan is at most {MAX_PLAN_BYTES}", path.display()));
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let draft: Value = serde_json::from_str(&text).map_err(|e| format!("{} is not JSON: {e}", path.display()))?;
    let root = std::fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    let problems = harness_orchestra::plan::problems(&draft, &root.to_string_lossy(), None);
    if !problems.is_empty() {
        return Err(format!("the plan is refused:\n- {}", problems.join("\n- ")));
    }
    Ok(draft)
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
                task_class: p
                    .get("task_class")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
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
            notes.push(format!(
                "dispatch mode '{other}' is not available natively; using shadow"
            ));
            Mode::Shadow
        }
    }
}

fn finish(record: &RunRecord, as_json: bool, receipt: &str) -> i32 {
    crate::detach::announce(&record.run_id, &record.state);
    if !as_json {
        let held = record
            .history
            .last()
            .and_then(|h| h.get("reason"))
            .and_then(Value::as_str)
            == Some("plan_review");
        if let (true, Some(plan)) = (
            held && record.state == "paused",
            record.plan.as_ref().and_then(|p| Plan::from_json(p).ok()),
        ) {
            println!("\n{}", crate::show::plan_text(&plan));
            println!("  build it: cordata resume {} · drop it: cordata stop {}", record.run_id, record.run_id);
        }
        println!(
            "\n{}: {}{}",
            record.run_id,
            record.state,
            if record.reason.is_empty() {
                String::new()
            } else {
                format!(" — {}", record.reason)
            }
        );
        for w in &record.warnings {
            println!("  warning: {w}");
        }
        if !receipt.is_empty() {
            println!("{receipt}");
        }
        if matches!(record.state.as_str(), "to_review" | "done") {
            println!("  review: cordata review {id} · land: cordata land {id} · reject: cordata reject {id}", id = record.run_id);
        }
    }
    i32::from(record.state != "done")
}

/// Starts a new orchestrated run and returns its live [`RunHandle`] wrapper.
pub(crate) fn resolve_dispatch_mode(
    override_mode: Option<&str>,
    settings: &Settings,
    ledger: &Ledger,
    specs: &[cordata_orchestrator::dispatch::Spec],
    notes: &mut Vec<String>,
) -> Mode {
    let wanted = override_mode.map(str::to_owned).unwrap_or_else(|| {
        config::setting(settings, "orchestrator.dispatch")
            .and_then(Value::as_str)
            .unwrap_or("auto")
            .to_owned()
    });
    if wanted == "auto" {
        let (mode, note) = cordata_orchestrator::dispatch::graduate(
            &logged_outcomes(ledger),
            specs,
            config::setting_f64(settings, "orchestrator.lambda", 0.3),
        );
        notes.push(note);
        mode
    } else {
        mode_of(&wanted, notes)
    }
}

pub fn start_run(args: RunArgs, environ: HashMap<String, String>) -> Result<StartedRun, i32> {
    let started = std::time::Instant::now();
    cordata_orchestrator::synthesizer::sweep(std::time::Duration::from_secs(24 * 3600), None);
    let cwd = std::fs::canonicalize(&args.cwd).unwrap_or_else(|_| args.cwd.clone());
    let settings = settings_for(&cwd);
    if args.allow_direct {
        eprintln!("cordata run: {}", cordata_doctor::DIRECT_WARNING);
    }
    let requested = match crate::preflight::check(args.workers.as_deref(), &settings, &environ, args.allow_direct) {
        Ok(ready) => ready.families,
        Err(refused) => {
            eprintln!("cordata run: {}", refused.reason);
            return Err(refused.code);
        }
    };
    let mut notes = Vec::new();
    if config::setting(&settings, "orchestrator.pools").is_some() {
        let bad = cordata_quota::bad_pool_regexes(config::setting(&settings, "orchestrator.pools"));
        if !bad.is_empty() {
            notes.push(format!("orchestrator.pools: {} dropped, the regex does not compile; its models run under the default cap", bad.join(", ")));
        }
        let pooled = config::pools(&settings);
        let added: Vec<String> = cordata_quota::default_pools()
            .into_iter()
            .filter(|d| {
                requested.contains(&d.family) && !pooled.iter().any(|p| p.pool_id == d.pool_id)
            })
            .map(|d| d.pool_id)
            .collect();
        if !added.is_empty() {
            notes.push(format!("orchestrator.pools does not name {}: what it leaves out runs under those default caps (pass --workers to leave a family out)", added.join(", ")));
        }
    }
    let missing: Vec<&String> = requested.iter().filter(|f| !config::family_available(f, &environ)).collect();
    if !missing.is_empty() {
        notes.push(format!(
            "left out: {} (not installed, or no OLLAMA_API_KEY for ollama)",
            missing.iter().map(|f| f.as_str()).collect::<Vec<_>>().join(", ")
        ));
    }
    let route = config::route(&settings).map_err(|e| {
        eprintln!("cordata run: {e}");
        2
    })?;
    let proxy = match config::egress(&settings, &requested, args.allow_direct) {
        Ok(proxy) => proxy,
        Err(reason) => {
            eprintln!("cordata run: {reason}");
            return Err(NO_EGRESS);
        }
    };
    let ledger = Arc::new(open_ledger(&settings).map_err(|e| {
        eprintln!("{e}");
        2
    })?);
    let home = cordata_home(&environ);
    let (specs, dropped) = config::live_specs(
        config::only_models(config::specs(&requested), &settings),
        &environ,
    );
    notes.extend(dropped);
    if specs.is_empty() {
        eprintln!("cordata-run: no worker can run here: {}", notes.join("; "));
        return Err(NO_EGRESS);
    }
    let mode = resolve_dispatch_mode(
        args.dispatch.as_deref(),
        &settings,
        &ledger,
        &specs,
        &mut notes,
    );
    let checkpoints = Arc::new(GitCheckpoints::new(Store::new(&home)));
    let run_id = args
        .run_id
        .clone()
        .unwrap_or_else(|| format!("run-{}", machine::short_id()));
    let events_file = events_path(&home, &run_id);
    // Kept on StartedRun across finish_stream so runner.pid stays alive for the whole run (R4).
    let runner = crate::runner::RunnerMarker::new(&home, &run_id);
    let control_file = machine::artifacts_dir(&home, &run_id).join("control.ndjson");
    let config = run_args_to_config(&args, config::run_config(&settings));
    let workers = config::workers(&settings, &environ, &proxy);
    let lam = config::setting_f64(&settings, "orchestrator.lambda", 0.3);
    let mu = config::setting_f64(&settings, "orchestrator.mu", 0.5);
    if !args.json {
        let mut families: Vec<&str> = Vec::new();
        for spec in &specs {
            if !families.contains(&spec.candidate.family.as_str()) {
                families.push(&spec.candidate.family);
            }
        }
        for line in header(&run_id, &families, config.max_usd, &config.land, &notes) {
            println!("{line}");
        }
    }

    let (record_tx, record_rx) = tokio::sync::oneshot::channel();
    let (interrupt_tx, interrupt_rx) = tokio::sync::oneshot::channel();
    let (ledger_run, cp_run, home_run, run_id_run) = (
        ledger.clone(),
        checkpoints.clone(),
        home.clone(),
        run_id.clone(),
    );

    let handle = harness_orchestra::start(move |on_event, channel_controls| async move {
        let env_for_avail = environ.clone();
        let mut roster = LearnedRoster::new(
            specs,
            Bandit::open(&bandit_path(&home_run, &cwd)),
            &ledger_run,
            workers,
            mode,
            lam,
            mu,
            move |spec| config::family_available(&spec.candidate.family, &env_for_avail),
        );
        roster.route = route;
        let file_controls: Arc<dyn machine::RunControls> =
            Arc::new(FileControls::new(Some(control_file)));
        let controls: Arc<dyn machine::RunControls> =
            Arc::new(CombinedControls::new(channel_controls, file_controls));
        let world = World {
            roster: &mut roster,
            runs: ledger_run.store(),
            events: ledger_run.store(),
            handoffs: ledger_run.store(),
            quota: ledger_run.as_ref(),
            checkpoints: cp_run.as_ref(),
            audit_env: AuditEnv {
                checkpoints: cp_run.as_ref(),
                guard: &PatternGuard,
                environ,
            },
            research: Some(&FileResearch),
            synthesis: Some(&FileSynthesis),
            isolation: Some(Arc::new(CowIsolation::default())),
            on_event: Some(on_event),
            controls: Some(controls),
            home: home_run,
        };
        let mut machine = Machine::new(
            &args.goal,
            &cwd.to_string_lossy(),
            config,
            world,
            Some(run_id_run.as_str()),
            None,
            args.session_id.as_deref(),
        );
        machine.record.warnings.extend(notes);
        tokio::select! {
            _ = machine.run() => {}
            stop = interrupt_rx => stopped(&mut machine, stop),
        }
        let _ = record_tx.send(machine.record.clone());
    });

    Ok(StartedRun {
        run_id,
        handle,
        events_file,
        record_rx,
        interrupt_tx: Some(interrupt_tx),
        ledger,
        checkpoints,
        home,
        started,
        runner,
        _proxy: proxy,
    })
}

/// What a run says as it starts: its id, who works on it, its cap and how it lands, each note, and how to watch it.
pub fn header(run_id: &str, families: &[&str], max_usd: f64, land: &str, notes: &[String]) -> Vec<String> {
    let land = if land.is_empty() { "all" } else { land };
    let mut lines = vec![format!("{run_id} · workers {} · cap ${max_usd:.2} · land {land}", families.join(", "))];
    lines.extend(notes.iter().filter(|n| !n.is_empty()).map(|n| format!("  note: {n}")));
    lines.push(format!("  watch: cordata board {run_id} · pause: cordata pause {run_id}"));
    lines
}

pub async fn run(args: RunArgs) -> i32 {
    let as_json = args.json;
    match start_run(args, harness_security::env::vars()) {
        Ok(started) => started.finish_stream(as_json, true).await,
        Err(code) => code,
    }
}

mod resume;
pub use resume::resume;

pub fn status_cmd(as_json: bool, live: bool) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_default();
    let settings = settings_for(&cwd);
    let ledger = match Ledger::open_default(config::pools(&settings)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot open the ledger: {e}");
            return 2;
        }
    };
    let report = live.then(|| crate::live::refresh(&ledger));
    let mut data = status::status_data(&ledger, 6);
    if let Some(report) = report {
        data["live"] = report;
    }
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&data).expect("serializes")
        );
    } else {
        println!("{}", status::render(&data, true));
    }
    0
}
