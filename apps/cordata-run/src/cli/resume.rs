//! `cordata resume`: picks a stopped or parked run back up (moved out of `cli.rs`, harness RFC M7 guardrail: the CLI
//! module stays under 400 lines).

use super::*;

#[allow(clippy::too_many_arguments)]
pub async fn resume(run_id: &str, workers: Option<String>, allow_direct: bool, max_usd: Option<f64>, allow_weaker: bool, direction: Option<String>, redo_step: Option<String>, as_json: bool) -> i32 {
    let started = std::time::Instant::now();
    let environ: HashMap<String, String> = harness_security::env::vars();
    if allow_direct {
        eprintln!("cordata resume: {}", cordata_doctor::DIRECT_WARNING);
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
    // What this resume read, to check once it holds the lock: a runner that saved meanwhile makes this copy stale.
    let read_at = record.updated;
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
    if machine::TERMINAL.contains(&record.state.as_str()) {
        return finish(&record, as_json, "");
    }
    let cwd = PathBuf::from(&record.cwd);
    let settings = settings_for(&cwd);
    let mut run_config = config::run_config(&settings);
    if let Some(then) = &record.config {
        (run_config.max_usd, run_config.max_rounds) = (then.max_usd, then.max_rounds);
        run_config.max_usd_explicit |= then.max_usd_explicit;
        if then.plan_draft.is_some() {
            (run_config.plan_draft, run_config.research, run_config.max_replans) = (then.plan_draft.clone(), false, 0);
        }
    }
    if let Some(v) = max_usd { run_config.max_usd = v; run_config.max_usd_explicit = true; }
    let drift = machine::config_drift(&record, &run_config);
    if !drift.weakened.is_empty() && !allow_weaker {
        eprintln!("cordata-run: {run_id} was started with {} on and these settings turn it off. Fix the settings, or pass --allow-weaker-guards to continue anyway.", drift.weakened.join(", "));
        return 2;
    }
    let ledger = Arc::new(match open_ledger(&settings) {
        Ok(l) => l,
        Err(e) => { eprintln!("{e}"); return 2; }
    });
    let home = cordata_home(&environ);
    let families = match workers.as_deref() {
        Some(w) => match crate::preflight::parse_workers(w) {
            Ok(families) => families,
            Err(e) => { eprintln!("cordata resume: {e}"); return 2; }
        },
        None => config::enabled_families(&settings),
    };
    if !has_native_worker(&families, &environ) {
        eprintln!("cordata-run: no worker is available to resume {run_id}");
        return NO_NATIVE_WORKER;
    }
    let route = match config::route(&settings) {
        Ok(route) => route,
        Err(e) => { eprintln!("cordata-run: {e}"); return 2; }
    };
    // The lock is taken before anything is touched or bound, so two resumes started together cannot both drive the run.
    let runner = match crate::runner::RunnerMarker::acquire(&home, run_id) {
        Ok(runner) => runner,
        Err(crate::runner::NotRunner::AlreadyRunning) => {
            eprintln!("cordata-run: {run_id} already has a running process");
            return 1;
        }
        Err(crate::runner::NotRunner::Unusable(why)) => {
            eprintln!("cordata-run: cannot lock {run_id} ({why}); not resuming it unlocked");
            return 1;
        }
    };
    if machine::load(ledger.store(), run_id).map(|r| r.updated) != Some(read_at) {
        // Another runner saved it between the read and the lock. Exit 1 so a unit restarts and reads it afresh.
        eprintln!("cordata-run: {run_id} changed while this resume started; resume it again");
        return 1;
    }
    let proxy = match config::egress(&settings, &families, allow_direct) {
        Ok(proxy) => proxy,
        Err(reason) => {
            eprintln!("cordata-run: {reason}");
            return NO_EGRESS;
        }
    };
    let (specs, _) = config::live_specs(config::only_models(config::specs(&families), &settings), &environ);
    let checkpoints = Arc::new(GitCheckpoints::new(Store::new(&home)));
    let control_file = machine::artifacts_dir(&home, run_id).join("control.ndjson");
    if control_file.exists() {
        let _ = std::fs::write(&control_file, "");
    }
    let events_file = events_path(&home, run_id);
    let workers_map = config::workers(&settings, &environ, &proxy);
    let lam = config::setting_f64(&settings, "orchestrator.lambda", 0.3);
    let mu = config::setting_f64(&settings, "orchestrator.mu", 0.5);
    let mut dispatch_notes = Vec::new();
    let mode = resolve_dispatch_mode(None, &settings, &ledger, &specs, &mut dispatch_notes);

    let (record_tx, record_rx) = tokio::sync::oneshot::channel();
    let (interrupt_tx, interrupt_rx) = tokio::sync::oneshot::channel();
    let (ledger_run, cp_run, home_run) = (ledger.clone(), checkpoints.clone(), home.clone());

    let handle = harness_orchestra::start(move |on_event, channel_controls| async move {
        let env_for_avail = environ.clone();
        let mut roster = LearnedRoster::new(
            specs, Bandit::open(&bandit_path(&home_run, &cwd)), &ledger_run, workers_map, mode, lam, mu,
            move |spec| config::family_available(&spec.candidate.family, &env_for_avail),
        );
        roster.route = route;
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
            stop = interrupt_rx => stopped(&mut machine, stop),
        }
        let _ = record_tx.send(machine.record.clone());
    });

    let (code, _) = StartedRun { run_id: run_id.to_owned(), handle, events_file, record_rx, interrupt_tx: Some(interrupt_tx), ledger, checkpoints, home, started, runner, _proxy: proxy }
        .finish_stream_state(as_json, true)
        .await;
    code
}

