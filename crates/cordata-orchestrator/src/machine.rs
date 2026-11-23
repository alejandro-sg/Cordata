//! Compatibility layer over [`harness_orchestra::Kernel`] (L2) and [`pipeline_coding::CodingMachine`] (L3)
//! wiring `dispatch::classify`, `Knowledge`, and `cordata-bus` (harness RFC M6c).

use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use harness_orchestra::executor::PeerBus;
use harness_orchestra::quota::QuotaLedger;
use harness_store::{EventLog, RunStore};
use pipeline_coding::{BusFactory, CodingMachine, CodingWorld};

pub use harness_orchestra::kernel::{EventListener, Kernel, artifacts_dir, load, load_versioned, recent};
pub use harness_orchestra::record::{ConfigDrift, HandoffStore, RunConfig, RunRecord, config_drift, short_id};
pub use harness_orchestra::roster::{Roster, StaticRoster};
pub use harness_orchestra::transport::{ControlRequest, Isolation, RunControls};
pub use harness_protocol::TERMINAL;
pub use pipeline_coding::{PLAN_BRIEF, Research, Synthesis, Verified, across_families, draft_schema, walkthrough};

use crate::audit::AuditEnv;
use crate::checkpoints::Checkpoints;
use crate::dispatch::{self, Candidate, Outcome};
use crate::executor::{CordataBusAdapter, Runnable};
use crate::knowledge::Knowledge;

/// A [`dispatch::Dispatcher`] (the learned policy) plus the workers its candidates run on.
pub struct DispatchRoster<'d> {
    pub dispatcher: &'d mut dyn dispatch::Dispatcher,
    pub workers: HashMap<String, Arc<dyn crate::worker::Worker>>,
    pub profile: HashMap<String, (i64, f64)>,
}

impl Roster for DispatchRoster<'_> {
    fn rank(&mut self, role: &str, task_class: &str, exclude: &HashSet<String>) -> Vec<Runnable> {
        self.dispatcher
            .rank(role, task_class, exclude)
            .into_iter()
            .filter_map(|c| self.workers.get(&c.worker_id).cloned().map(|worker| Runnable { candidate: c, worker }))
            .collect()
    }

    fn observe(&mut self, role: &str, task_class: &str, candidate: &Candidate, outcome: &Outcome) {
        self.dispatcher.observe(role, task_class, candidate, outcome);
    }

    fn profile(&self) -> HashMap<String, (i64, f64)> {
        self.profile.clone()
    }
}

/// Everything a machine needs from the world besides its goal.
pub struct World<'a> {
    pub roster: &'a mut dyn Roster,
    pub runs: &'a dyn RunStore,
    pub events: &'a dyn EventLog,
    pub handoffs: &'a dyn HandoffStore,
    pub quota: &'a dyn QuotaLedger,
    pub checkpoints: &'a dyn Checkpoints,
    pub audit_env: AuditEnv<'a>,
    pub research: Option<&'a dyn Research>,
    pub synthesis: Option<&'a dyn Synthesis>,
    pub on_event: Option<EventListener>,
    pub controls: Option<Arc<dyn RunControls>>,
    /// Copy-on-write step sandboxes for multi-step waves; without one a wave shares the working tree.
    pub isolation: Option<Arc<dyn Isolation>>,
    pub home: PathBuf,
}

fn cordata_bus_factory() -> BusFactory {
    Box::new(|home: &Path, run_id: &str| {
        if !std::env::var_os("CORDATA_BUS").is_none_or(|v| v != "off") {
            return None;
        }
        let command = cordata_bus::binary()?;
        Some(
            cordata_bus::Bus::start(&home.join("bus"), run_id, &command)
                .map(|bus| Arc::new(CordataBusAdapter(Arc::new(bus))) as Arc<dyn PeerBus>)
                .map_err(|e| e.to_string()),
        )
    })
}

fn into_coding_world<'a>(world: World<'a>, project: &Path) -> CodingWorld<'a> {
    let knowledge = Knowledge::load(Knowledge::path_for(&world.home, project));
    CodingWorld {
        roster: world.roster,
        runs: world.runs,
        events: world.events,
        handoffs: world.handoffs,
        quota: world.quota,
        checkpoints: world.checkpoints,
        audit_env: world.audit_env,
        research: world.research,
        synthesis: world.synthesis,
        on_event: world.on_event,
        observers: Vec::new(),
        controls: world.controls,
        isolation: world.isolation,
        home: world.home,
        linter: None,
        lessons: Some(Box::new(knowledge)),
        bus_factory: Some(cordata_bus_factory()),
    }
}

pub struct Machine<'a>(CodingMachine<'a>);

impl<'a> Deref for Machine<'a> {
    type Target = Kernel<'a>;
    fn deref(&self) -> &Self::Target {
        &self.0.kernel
    }
}

impl<'a> DerefMut for Machine<'a> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0.kernel
    }
}

impl<'a> Machine<'a> {
    pub fn new(
        goal: &str,
        project: &str,
        config: RunConfig,
        world: World<'a>,
        run_id: Option<&str>,
        task_class: Option<&str>,
        session_id: Option<&str>,
    ) -> Self {
        let real_project = std::fs::canonicalize(project).unwrap_or_else(|_| PathBuf::from(project));
        let class = task_class.map_or_else(|| dispatch::classify(goal, None), str::to_owned);
        let coding_world = into_coding_world(world, &real_project);
        Self(CodingMachine::new(goal, project, config, coding_world, run_id, Some(&class), session_id))
    }

    pub fn with_record(record: RunRecord, config: RunConfig, world: World<'a>) -> Self {
        let real_project = std::fs::canonicalize(&record.cwd).unwrap_or_else(|_| PathBuf::from(&record.cwd));
        let coding_world = into_coding_world(world, &real_project);
        Self(CodingMachine::with_record(record, config, coding_world))
    }

    pub async fn run(&mut self) -> &RunRecord {
        self.0.run().await
    }

    pub fn interrupted(&mut self) {
        self.0.interrupted();
    }
}

pub async fn resume(run_id: &str, config: RunConfig, world: World<'_>, allow_weaker: bool) -> Result<Option<RunRecord>, ConfigDrift> {
    let Some(record) = load(world.runs, run_id) else { return Ok(None) };
    if TERMINAL.contains(&record.state.as_str()) {
        return Ok(Some(record));
    }
    let drift = config_drift(&record, &config);
    if !drift.weakened.is_empty() && !allow_weaker {
        return Err(drift);
    }
    let mut machine = Machine::with_record(record, config, world);
    machine.run().await;
    Ok(Some(machine.0.kernel.record))
}
