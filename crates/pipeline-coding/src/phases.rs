//! Coding-specific orchestrator pipeline phases (`RESEARCH`, `PLAN`, `EXECUTE`, `SYNTHESIZE`,
//! `HARDEN`, `AUDIT`, `CONFORMANCE`) driving the generic [`harness_orchestra::Kernel`].

use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::LocalBoxFuture;
use harness_orchestra::checkpoints::Checkpoints;
use harness_orchestra::executor::{Config as ExecConfig, ExecResult, PeerBus, PromptContextFn, StepCheck, StepCheckFilter};
use harness_orchestra::kernel::{EventListener, Kernel, KernelWorld, PhasePipeline, artifacts_dir, exec_controls, load};
use harness_orchestra::observer::Observer;
use harness_orchestra::plan::{self, Options, Plan, PlanError, Step};
use harness_orchestra::quota::QuotaLedger;
use harness_orchestra::record::{ConfigDrift, HandoffStore, RunConfig, RunRecord, config_drift};
use harness_orchestra::roster::{Outcome, Roster, Runnable};
use harness_orchestra::scope;
use harness_orchestra::transport::{Isolation, RunControls};
use harness_orchestra::types::{Role, TERMINAL};
use harness_security::redact;
use harness_store::{EventLog, RunStore};
use serde_json::{Value, json};

use crate::audit::{self, AuditEnv, AuditReport, ErgonomicsLinter, Gap};
use crate::research::Research;

pub const PLAN_BRIEF: &str = "Plan the work below for this project. Steps must be small and ordered; each lists exactly the files it may create or change (file_scope, project-relative). Acceptance criteria must be checkable without judgement: a command or test with its expected exit code, a file that must exist or must not change, or 'path::regex'. To require that something is gone, use the regex_absent type ('path::regex', where path is a file or a directory): it passes when nothing there matches or the path no longer exists; never use regex_match on a file the plan deletes. Every verifier command must exit 0 exactly when the work is right: a bare grep for text that should be absent exits 1 on success, so write `! grep ...` or use regex_absent, and never end a command with `; echo ...` or `|| true`. Prefer the project's own test command as a criterion. For every step also give `behavior` (what a person can observe once the step is done, in plain words, no file names) and `because` (the problem it removes).";

/// The draft schema a planner answers against.
pub fn draft_schema() -> Value {
    json!({"type": "object", "required": ["goal", "acceptance_criteria", "steps"], "additionalProperties": true, "properties": {
        "goal": {"type": "string", "minLength": 1},
        "acceptance_criteria": {"type": "array", "minItems": 1, "maxItems": plan::MAX_CRITERIA, "items": {"type": "object", "required": ["id", "type", "description"], "properties": {
            "id": {"type": "string"}, "type": {"enum": plan::CRITERION_TYPES}, "description": {"type": "string"}, "target": {"type": "string"},
            "expected_exit_code": {"type": "integer"}, "timeout_s": {"type": "number"}}}},
        "steps": {"type": "array", "minItems": 1, "maxItems": plan::MAX_STEPS, "items": {"type": "object", "required": ["step_id", "name", "description", "file_scope"], "properties": {
            "step_id": {"type": "string"}, "name": {"type": "string"}, "description": {"type": "string"}, "file_scope": {"type": "array", "items": {"type": "string"}},
            "risk": {"enum": plan::RISKS}, "rollback_policy": {"enum": plan::ROLLBACK}, "grounded_in": {"type": "array", "items": {"type": "string"}},
            "complexity": {"enum": plan::COMPLEXITIES}, "depends_on": {"type": "array", "items": {"type": "string"}},
            "behavior": {"type": "string"}, "because": {"type": "string"}, "lane": {"type": "string"}}}},
        "verifier_commands": {"type": "array", "items": {"type": "string"}}, "assumptions": {"type": "array", "items": {"type": "string"}}}})
}

/// The consistency check on what parallel steps harvested (`synthesizer.check`): each problem rendered as one line.
pub trait Synthesis {
    fn check(&self, project: &str, files: &[String]) -> Vec<String>;
}

/// Optional project-level lessons hook (implemented by `cordata-orchestrator::knowledge` / `harness-learn`).
pub trait LessonHook {
    fn brief(&self) -> String;
    fn record_lessons(&mut self, record: &RunRecord) -> Result<(), String>;
}

/// Factory for starting a peer message bus on demand when an execute wave begins.
/// Returns `None` when disabled or unconfigured, `Some(Err(..))` only when starting failed.
pub type BusFactory = Box<dyn FnMut(&Path, &str) -> Option<Result<Arc<dyn PeerBus>, String>>>;

/// What the run did, for a person: the outcome, each step with its worker, the audit, handoffs and warnings, from the
/// record (no model writes it).
pub fn walkthrough(record: &RunRecord) -> String {
    let first = |role: &str, default: &str| record.workers_of(role).first().cloned().unwrap_or_else(|| default.to_owned());
    let (plan_worker, harden_worker, audit_worker) = (first("plan", "planner"), first("harden", "reviewer"), first("audit", "auditor"));
    let mut lines = vec![
        format!("# Walkthrough — {}", record.run_id),
        String::new(),
        format!("**Goal:** {}", record.goal),
        String::new(),
        format!("**Outcome:** {}{}", record.state, if record.reason.is_empty() { String::new() } else { format!(" — {}", record.reason) }),
        String::new(),
        "```mermaid".into(),
        "flowchart TD".into(),
    ];
    if record.research.is_some() {
        let research_worker = record.planner.clone().unwrap_or_else(|| first("research", "researcher"));
        lines.push(format!("    Start([\"Start\"]) --> Research[\"Research ({research_worker})\"]"));
        lines.push(format!("    Research --> Plan[\"Plan ({plan_worker})\"]"));
    } else {
        lines.push(format!("    Start([\"Start\"]) --> Plan[\"Plan ({plan_worker})\"]"));
    }
    let steps: Vec<&Value> = record.plan.as_ref().and_then(|p| p.get("steps")).and_then(Value::as_array).into_iter().flatten().collect();
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let mut prev = "Plan".to_owned();
    for (i, step) in steps.iter().enumerate() {
        let name = text(step, "name").filter(|n| !n.is_empty()).unwrap_or_else(|| format!("Step {}", i + 1)).replace('"', "'");
        let worker = text(step, "worker").filter(|w| !w.is_empty()).unwrap_or_else(|| "executor".into());
        lines.push(format!("    {prev} --> Step_{}[\"{name} ({worker})\"]", i + 1));
        prev = format!("Step_{}", i + 1);
    }
    lines.push(format!("    {prev} --> Harden[\"Harden ({harden_worker})\"]"));
    lines.push(format!("    Harden --> Audit[\"Audit ({audit_worker})\"]"));
    lines.push(format!("    Audit --> End([\"{}\"])", record.state.to_uppercase()));
    lines.push("```".into());

    if record.plan.is_some() {
        lines.extend(["".into(), "## Steps".into()]);
        for step in &steps {
            let attempts = step.get("attempts").and_then(Value::as_i64).unwrap_or(0);
            lines.push(format!(
                "- [{}] **{}** (`{}`) — {}{}",
                text(step, "status").unwrap_or_default(),
                text(step, "name").unwrap_or_default(),
                text(step, "step_id").unwrap_or_default(),
                text(step, "worker").filter(|w| !w.is_empty()).unwrap_or_else(|| "not run".into()),
                if attempts > 1 { format!(", {attempts} attempt(s)") } else { String::new() }
            ));
        }
    }
    if let Some(audit) = record.audit.as_ref().filter(|a| a.as_object().is_some_and(|o| !o.is_empty())) {
        let verdict = text(audit, "verdict").filter(|v| !v.is_empty());
        lines.extend([
            "".into(),
            "## Audit".into(),
            format!(
                "- deterministic checks: {}{}",
                if audit.get("tier1_ok").and_then(Value::as_bool).unwrap_or(false) { "passed" } else { "FAILED" },
                verdict.map_or(String::new(), |v| format!("; reviewer verdict: {v}"))
            ),
        ]);
        for c in audit.get("checks").and_then(Value::as_array).into_iter().flatten() {
            let detail = text(c, "detail").map(|d| d.lines().next().unwrap_or("").to_owned()).unwrap_or_default();
            lines.push(format!(
                "- {} ({}): {} — {}",
                text(c, "id").unwrap_or_default(),
                text(c, "kind").unwrap_or_default(),
                if c.get("ok").and_then(Value::as_bool).unwrap_or(false) { "ok" } else { "FAIL" },
                detail
            ));
        }
        for refused in audit.get("screened_out").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            lines.push(format!("- refused by the command screen: `{refused}`"));
        }
        let changed: Vec<&str> = audit.get("changed").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).take(200).collect();
        if !changed.is_empty() {
            lines.extend(["".into(), "## Changed files".into()]);
            lines.extend(changed.iter().map(|p| format!("- `{p}`")));
        }
    }
    if !record.handoffs.is_empty() || record.drift_retries > 0 || record.replans > 0 {
        lines.extend([
            "".into(),
            "## Recovery".into(),
            format!("- handoffs: {} · fix passes: {} · replans: {}", record.handoffs.len(), record.drift_retries, record.replans),
            "> [!NOTE]".into(),
            format!("> Autonomous self-correction invoked: {} handoff(s), {} drift fix pass(es), {} replan(s).", record.handoffs.len(), record.drift_retries, record.replans),
        ]);
    }
    if !record.usage.is_empty() {
        lines.extend([
            "".into(),
            "## Usage".into(),
            "| role | worker | calls | tokens in | tokens out | cost |".into(),
            "| --- | --- | ---: | ---: | ---: | ---: |".into(),
        ]);
        for row in &record.usage {
            let n = |k: &str| row.get(k).and_then(Value::as_i64).unwrap_or(0);
            lines.push(format!(
                "| {} | `{}` | {} | {} | {} | ${:.4} |",
                text(row, "role").unwrap_or_default(),
                text(row, "worker").unwrap_or_default(),
                n("calls"),
                n("tokens_in"),
                n("tokens_out"),
                row.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0)
            ));
        }
    }
    if !record.warnings.is_empty() {
        lines.extend(["".into(), "## Warnings".into(), "> [!WARNING]".into()]);
        lines.extend(record.warnings.iter().map(|w| format!("> - {w}")));
    }
    let mut artifacts: Vec<&str> = Vec::new();
    if record.research.is_some() {
        artifacts.push("research.md");
    }
    if record.plan.is_some() {
        artifacts.push("plan.md");
    }
    artifacts.push("walkthrough.md");
    lines.extend(["".into(), "## Artifacts".into()]);
    lines.extend(artifacts.iter().map(|a| format!("- `{a}`")));
    lines.join("\n") + "\n"
}

/// Writes `research.md`, `plan.md`, and `walkthrough.md` into `<home>/orchestrator/<run_id>/`.
pub fn render_artifacts(home: &Path, record: &RunRecord, research: Option<&dyn Research>) {
    use std::os::unix::fs::PermissionsExt;
    let target = artifacts_dir(home, &record.run_id);
    let private = |p: &Path, mode: u32| {
        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode));
    };
    if std::fs::create_dir_all(&target).is_err() {
        return;
    }
    private(&target, 0o700);
    let mut files: Vec<(&str, String)> = Vec::new();
    if let (Some(brief), Some(research)) = (&record.research, research) {
        files.push(("research.md", research.render(brief)));
    }
    if let Some(plan) = record.plan.as_ref().and_then(|p| Plan::from_json(p).ok()) {
        files.push(("plan.md", plan.render()));
    }
    files.push(("walkthrough.md", walkthrough(record)));
    for (name, text) in files {
        if std::fs::write(target.join(name), text).is_ok() {
            private(&target.join(name), 0o600);
        }
    }
}

/// Coding-specific phases and state owned by [`CodingMachine`].
pub struct CodingPipeline<'a> {
    pub audit_env: AuditEnv<'a>,
    pub research: Option<&'a dyn Research>,
    pub synthesis: Option<&'a dyn Synthesis>,
    pub linter: Option<&'a dyn ErgonomicsLinter>,
    pub lessons: Option<Box<dyn LessonHook>>,
    pub bus_factory: Option<BusFactory>,
    last_report: Option<AuditReport>,
    step_check_command: Option<Option<String>>,
    screened: audit::Screen,
    bus: Option<Arc<dyn PeerBus>>,
    /// What the plan's command checks said before any step ran; `None` until then.
    baseline: Option<crate::baseline::Baseline>,
}

impl<'a> CodingPipeline<'a> {
    pub fn new(audit_env: AuditEnv<'a>, research: Option<&'a dyn Research>, synthesis: Option<&'a dyn Synthesis>) -> Self {
        Self {
            audit_env,
            research,
            synthesis,
            linter: None,
            lessons: None,
            bus_factory: None,
            last_report: None,
            step_check_command: None,
            screened: audit::Screen::default(),
            bus: None,
            baseline: None,
        }
    }

    fn transition(&self, kernel: &mut Kernel<'_>, state: &str, detail: Value) {
        let (home, research) = (kernel.home.clone(), self.research);
        kernel.transition_with(state, detail, &|r| render_artifacts(&home, r, research));
    }

    fn fail(&self, kernel: &mut Kernel<'_>, reason: &str) {
        let (home, research) = (kernel.home.clone(), self.research);
        kernel.fail_with(reason, &|r| render_artifacts(&home, r, research));
    }

    fn replan_or_fail(&self, kernel: &mut Kernel<'_>, reasons: &[String], why: &str) {
        let (home, research) = (kernel.home.clone(), self.research);
        kernel.replan_or_fail_with(reasons, why, &|r| render_artifacts(&home, r, research));
    }

    fn cancel(&self, kernel: &mut Kernel<'_>, req: &harness_orchestra::transport::ControlRequest) {
        let (home, research) = (kernel.home.clone(), self.research);
        kernel.cancel_with(req, &|r| render_artifacts(&home, r, research));
    }

    fn lesson_brief(&self) -> String {
        self.lessons.as_ref().map_or_else(String::new, |l| l.brief())
    }

    fn run_bus(&mut self, kernel: &Kernel<'_>) -> Option<Arc<dyn PeerBus>> {
        if self.bus.is_none()
            && let Some(factory) = &mut self.bus_factory
            && let Some(res) = factory(&kernel.home, &kernel.record.run_id)
        {
            match res {
                Ok(bus) => self.bus = Some(bus),
                Err(error) => kernel.emit(harness_protocol::RunEventKind::BusUnavailable, json!({"error": error})),
            }
        }
        self.bus.clone()
    }

    async fn step_check(&mut self, kernel: &mut Kernel<'_>) -> Option<StepCheck> {
        const TIMEOUT_S: f64 = 900.0;
        if self.step_check_command.is_none() {
            let mut command = kernel.config.step_check.then(|| audit::build_check_command(Path::new(&kernel.project))).flatten();
            if let Some(cmd) = &command
                && let Some(problem) = audit::build_check(&kernel.project, cmd, TIMEOUT_S, &self.audit_env.environ).await
            {
                let first = problem.lines().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(200).collect::<String>();
                kernel.record.warnings.push(format!("per-step build check off: the project did not pass `{cmd}` before the first step ({first})"));
                command = None;
            }
            kernel.emit(harness_protocol::RunEventKind::StepCheck, json!({"command": command}));
            self.step_check_command = Some(command);
        }
        let command = self.step_check_command.clone().flatten()?;
        let environ = self.audit_env.environ.clone();
        Some(Arc::new(move |root: PathBuf| {
            let (command, environ) = (command.clone(), environ.clone());
            Box::pin(async move { audit::build_check(&root.to_string_lossy(), &command, TIMEOUT_S, &environ).await })
        }))
    }

    async fn research_phase(&mut self, kernel: &mut Kernel<'_>) {
        let Some(research) = self.research else {
            kernel.record.warnings.push("research skipped: no research backend is configured; planning without a brief".into());
            self.transition(kernel, "plan", json!({"research": "skipped"}));
            return;
        };
        let mut problems: Vec<String> = Vec::new();
        let ranked = kernel.rank("plan");
        for candidate in kernel.usable(ranked) {
            let mut feedback: Vec<String> = Vec::new();
            for attempt in 1..=2 {
                let prompt = research.prompt(&kernel.record.goal, &feedback);
                let timeout = kernel.config.plan_timeout_s;
                let result = kernel.one_shot(Role::Plan, &candidate, &prompt, Some(research.schema()), Vec::new(), timeout, "research").await;
                if result.status != "completed" {
                    problems.push(format!("{}: {}", candidate.key(), result.error_message.clone().unwrap_or_else(|| result.status.clone())));
                    break;
                }
                let verified = research.verify(result.structured.as_ref(), &kernel.project);
                if !verified.refused {
                    let findings = verified.brief.get("findings").and_then(Value::as_array).map_or(0, Vec::len);
                    if !verified.dropped.is_empty() {
                        let names: Vec<String> = verified.dropped.iter().take(10).map(|d| if d.is_empty() { "?".into() } else { d.clone() }).collect();
                        kernel.record.warnings.push(format!("research: {} finding(s) without verifiable evidence dropped ({})", verified.dropped.len(), names.join(", ")));
                    }
                    kernel.record.research = Some(verified.brief);
                    kernel.record.planner = Some(candidate.key());
                    self.transition(kernel, "plan", json!({"researcher": candidate.key(), "findings": findings, "dropped": (!verified.dropped.is_empty()).then_some(verified.dropped.len())}));
                    return;
                }
                if attempt == 2 {
                    kernel.observe("plan", &candidate.candidate, Outcome::default());
                    self.fail(kernel, &format!("the research brief by {} was refused twice: {}", candidate.key(), verified.reasons.iter().take(5).cloned().collect::<Vec<_>>().join("; ")));
                    return;
                }
                feedback = verified.reasons.into_iter().take(20).collect();
            }
            kernel.observe("plan", &candidate.candidate, Outcome::default());
        }
        let tail = if problems.is_empty() { String::new() } else { format!(" ({})", problems.iter().take(3).cloned().collect::<Vec<_>>().join("; ")) };
        kernel.record.warnings.push(format!("research skipped: no usable planner produced a brief{tail}; planning without one"));
        self.transition(kernel, "plan", json!({"research": "skipped"}));
    }

    async fn plan_phase(&mut self, kernel: &mut Kernel<'_>, feedback: &[String]) -> bool {
        let mut prompt = format!("{PLAN_BRIEF}\n\nThe work:\n{}", kernel.record.goal);
        let learned = self.lesson_brief();
        if !learned.is_empty() {
            prompt.push_str(&format!("\n\n{learned}"));
        }
        let mut findings: Option<HashSet<String>> = None;
        if let Some(brief) = kernel.record.research.clone() {
            findings = Some(
                brief
                    .get("findings")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|f| f.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned))
                    .collect(),
            );
            let rendered = self.research.map(|r| r.render(&brief)).unwrap_or_default();
            prompt.push_str(&format!("\n\nA verified research brief of this project follows. Ground every step in it: list the ids of the findings each step relies on in its grounded_in field, and cite only these ids.\n\n{rendered}"));
        }
        if !feedback.is_empty() {
            prompt.push_str(&format!("\n\nA previous plan did not work out. Plan again, taking this into account:\n- {}", feedback.iter().take(30).cloned().collect::<Vec<_>>().join("\n- ")));
        }
        let mut problems: Vec<String> = Vec::new();
        let ranked = kernel.rank("plan");
        let mut planners = kernel.usable(ranked);
        if let Some(preferred) = kernel.record.planner.clone() {
            planners.sort_by_key(|c| c.key() != preferred);
        }
        let mut queue: Vec<(Runnable, bool)> = across_families(planners).into_iter().take(3).map(|c| (c, false)).collect();
        queue.reverse();
        while let Some((candidate, retried)) = queue.pop() {
            let timeout = kernel.config.plan_timeout_s;
            let mut full_prompt = prompt.clone();
            let repomap = harness_repomap::render_cached(Path::new(&kernel.project), &prompt, &[], 2000);
            if !repomap.trim().is_empty() {
                full_prompt.push_str(&format!("\n\nRepository structure and key definitions:\n```\n{}\n```", repomap.trim()));
            }
            let result = kernel.one_shot(Role::Plan, &candidate, &full_prompt, Some(draft_schema()), Vec::new(), timeout, "plan").await;
            if result.status != "completed" {
                problems.push(format!("{}: {}", candidate.key(), result.error_message.clone().unwrap_or_else(|| result.status.clone())));
                kernel.observe("plan", &candidate.candidate, Outcome::default());
                continue;
            }
            let draft = result.structured.clone().unwrap_or(Value::Null);
            let options = Options { max_usd: kernel.config.max_usd, max_tokens: kernel.config.max_tokens, plan_id: None, version: kernel.record.replans + 1 };
            let drafted = match plan::from_draft(&draft, &kernel.project, options, findings.as_ref()) {
                Ok(plan) => self.screened_plan(kernel, plan).await,
                Err(refused) => Err(refused),
            };
            match drafted {
                Ok(plan) => {
                    let (id, steps) = (plan.plan_id.clone(), plan.steps.len());
                    kernel.plan = Some(plan);
                    if kernel.config.review_plan {
                        kernel.record.resume_state = Some("execute".into());
                        kernel.record.reason = "the plan awaits approval: read plan.md, then resume the run to build it".into();
                        self.transition(kernel, "paused", json!({"reason": "plan_review", "plan_id": id, "steps": steps, "planner": candidate.key(), "resume": "execute"}));
                        return true;
                    }
                    self.transition(kernel, "execute", json!({"plan_id": id, "steps": steps, "planner": candidate.key()}));
                    return true;
                }
                Err(PlanError { problems: refusals }) => {
                    problems.push(format!("{}: the plan was refused: {}", candidate.key(), refusals.join("; ")));
                    kernel.observe("plan", &candidate.candidate, Outcome::default());
                    prompt.push_str(&format!("\n\nYour previous answer was refused:\n- {}", refusals.iter().take(20).cloned().collect::<Vec<_>>().join("\n- ")));
                    if !retried {
                        queue.push((candidate, true));
                    }
                }
            }
        }
        kernel.record.reason = format!("no usable plan: {}", if problems.is_empty() { "no planner has quota left".to_owned() } else { problems.join("; ") });
        false
    }

    async fn execute_phase(&mut self, kernel: &mut Kernel<'_>, extra_prompt: &str, steps: Option<Vec<Step>>) -> ExecResult {
        let base = kernel.plan.clone().expect("a plan exists");
        let fix_pass = steps.is_some();
        let plan = match steps {
            Some(steps) => Plan { steps, ..base.clone() },
            None => base.clone(),
        };
        let start = kernel.resume_packet.take();
        let recovering = !kernel.recovery_note.is_empty() && !fix_pass;
        let ranked = kernel.rank("execute");
        let usable = kernel.usable(ranked.clone());
        let candidates = if usable.is_empty() { ranked } else { usable };
        let learned = self.lesson_brief();
        let own = if extra_prompt.is_empty() && recovering { kernel.recovery_note.clone() } else { extra_prompt.to_owned() };
        let extra = [own, learned].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n");
        let prompt_context: PromptContextFn = Arc::new(|project: &Path, desc: &str, file_scope: &[String]| {
            let mentioned: Vec<&str> = file_scope.iter().map(String::as_str).collect();
            let repomap = harness_repomap::render_cached(project, desc, &mentioned, 1000);
            if repomap.trim().is_empty() {
                None
            } else {
                Some(format!("\n\nRepository definitions relevant to this step:\n```\n{}\n```", repomap.trim()))
            }
        });
        let step_check_filter: StepCheckFilter = Arc::new(|files: &[String]| audit::touches_build(files));
        let cfg = ExecConfig {
            timeout_s: kernel.config.step_timeout_s,
            extra_prompt: extra,
            start_packet: start,
            profile: kernel.roster.profile(),
            route: kernel.roster.route(),
            max_parallel: kernel.config.max_parallel,
            strongest_first: recovering || fix_pass,
            isolate: kernel.config.isolate_waves,
            isolation: kernel.isolation.clone(),
            on_event: kernel.on_event.clone(),
            observers: kernel.observers.clone(),
            controls: kernel.controls.clone().map(exec_controls),
            bus: self.run_bus(kernel),
            benched: kernel.benched.clone(),
            artifacts_dir: Some(kernel.artifacts_dir()),
            step_check: self.step_check(kernel).await,
            step_check_filter: Some(step_check_filter),
            prompt_context: Some(prompt_context),
            blocked_wait_s: kernel.config.blocked_wait_s,
            epochs: kernel.record.epochs.clone(),
            ..ExecConfig::default()
        };
        let (result, _) = kernel.execute_plan(cfg, plan, candidates, fix_pass).await;
        if recovering && result.status == "completed" {
            kernel.recovery_note.clear();
        }
        result
    }

    pub(crate) fn executor_families(&mut self, kernel: &mut Kernel<'_>) -> HashSet<String> {
        let mut families = kernel.exec_families.clone();
        let used: HashSet<String> = kernel.record.workers_of("execute").iter().cloned().collect();
        for c in kernel.rank("execute") {
            if used.contains(&c.key()) {
                families.insert(c.candidate.model_family);
            }
        }
        families
    }

    async fn harden_phase(&mut self, kernel: &mut Kernel<'_>) {
        let plan = kernel.plan.clone().expect("a plan exists");
        let families = self.executor_families(kernel);
        let class = kernel.record.task_class.clone();
        let ranked = kernel.roster.rank("harden", &class, &families);
        let ranked: Vec<Runnable> = kernel.usable(ranked).into_iter().filter(|c| !families.contains(&c.candidate.model_family)).collect();
        let Some(candidate) = ranked.first().cloned() else {
            let mut names: Vec<&String> = families.iter().collect();
            names.sort();
            kernel.record.warnings.push(format!("harden skipped: no reviewer from a model family other than the executors' ({}) is enabled and has quota", names.into_iter().cloned().collect::<Vec<_>>().join(", ")));
            return;
        };
        let snap = kernel.checkpoints.take(Path::new(&kernel.project), &kernel.record.run_id, "harden", "harden");
        let (diff, stat) = kernel.record.start_checkpoint.as_deref().map_or((String::new(), String::new()), |id| kernel.checkpoints.diff_since(Path::new(&kernel.project), id, None));
        let scope: Vec<String> = plan.scope_union().into_iter().map(str::to_owned).collect();
        let commands: Vec<String> = plan.acceptance_criteria.iter().filter(|c| matches!(c.kind.as_str(), "command" | "test") && !c.target.is_empty()).map(|c| c.target.clone()).chain(plan.verifier_commands.iter().cloned()).collect();
        let findings: Vec<Value> = kernel.record.research.as_ref().and_then(|r| r.get("findings")).and_then(Value::as_array).into_iter().flatten().filter(|f| f.is_object()).cloned().collect();
        let diff_masked = redact::scrub(&diff.chars().take(audit::MAX_DIFF_FOR_MODEL).collect::<String>()).0;
        let criteria = plan.acceptance_criteria.iter().map(|c| format!("- {}: {}", c.id, c.description)).collect::<Vec<_>>().join("\n");
        let command_lines = if commands.is_empty() { "   (the plan lists none)".to_owned() } else { commands.iter().map(|c| format!("   - `{c}`")).collect::<Vec<_>>().join("\n") };
        let gap_lines = if findings.is_empty() {
            " (there is none: close gaps against the goal and criteria)".to_owned()
        } else {
            format!(":\n{}", findings.iter().map(|f| format!("   - [{}] {}", f.get("id").and_then(Value::as_str).unwrap_or("None"), f.get("claim").and_then(Value::as_str).unwrap_or("None"))).collect::<Vec<_>>().join("\n"))
        };
        let prompt = format!(
            "Goal: {}\n\nThe change so far ({stat}):\n<<<UNTRUSTED_DIFF>>>\n{diff_masked}\n<<<END_UNTRUSTED_DIFF>>>\n\nReview it for bugs, unhandled edge cases and security problems against the goal and these criteria:\n{criteria}\n\nYour mandate:\n1. Run the plan's acceptance commands:\n{command_lines}\n2. Fix real failures only, and only inside the step scope: {}\n3. Close gaps against the research brief{gap_lines}\n4. Do not widen the scope: no new files or edits outside it, no unrelated refactors.",
            plan.goal,
            if scope.is_empty() { "(none)".to_owned() } else { scope.join(", ") }
        );
        let timeout = kernel.config.step_timeout_s;
        let result = kernel.one_shot(Role::Harden, &candidate, &prompt, None, scope, timeout, "harden").await;
        let bad = result.status != "completed" || !result.out_of_scope.is_empty();
        if bad && snap.ok
            && let Some(id) = &snap.id
        {
            kernel.checkpoints.restore(Path::new(&kernel.project), id, None, &kernel.record.run_id);
        }
        if bad {
            let why = result.error_message.clone().unwrap_or_else(|| format!("wrote outside the scope: {}", result.out_of_scope.join(", ")));
            kernel.record.warnings.push(format!("harden by {} discarded: {why}", candidate.key()));
        }
    }

    fn conformance_loop(&self, kernel: &Kernel<'_>) -> bool {
        kernel.config.conformance && kernel.record.research.is_some()
    }

    async fn screened_plan(&mut self, kernel: &mut Kernel<'_>, mut plan: Plan) -> Result<Plan, PlanError> {
        let screen = self.screen_commands(kernel, &plan).await;
        let refused = |command: &str| screen.scores.get(command).filter(|(risk, _)| *risk >= audit::GUARD_REFUSE).map(|(_, why)| why.clone());
        let problems: Vec<String> = plan
            .acceptance_criteria
            .iter()
            .filter(|c| matches!(c.kind.as_str(), "command" | "test"))
            .filter_map(|c| refused(&c.target).map(|why| format!("criterion {} runs `{}`, which the command screen refuses: {why}. Give it a command whose exit code depends on what it checks (no `; echo ...`, no `|| true`), or use another criterion type", scope::py_repr(&c.id), c.target)))
            .collect();
        if !problems.is_empty() {
            return Err(PlanError { problems });
        }
        let (kept, dropped): (Vec<String>, Vec<String>) = std::mem::take(&mut plan.verifier_commands).into_iter().partition(|c| refused(c).is_none());
        plan.verifier_commands = kept;
        for command in dropped {
            let why = refused(&command).unwrap_or_default();
            kernel.record.warnings.push(format!("verifier dropped from the plan, the command screen refuses it: `{command}` ({why})"));
        }
        Ok(plan)
    }

    async fn screen_commands(&mut self, kernel: &mut Kernel<'_>, plan: &Plan) -> audit::Screen {
        let fresh: Vec<String> = audit::audit_commands(plan).into_iter().filter(|c| !self.screened.scores.contains_key(c)).collect();
        let mut notes = Vec::new();
        if fresh.is_empty() {
            // nothing new to screen
        } else if !kernel.config.screen {
            notes.push("the command screen is off (orchestrator.screen); the pattern guard checked the audit's commands alone".to_owned());
        } else {
            let ranked = kernel.rank("audit");
            let mut usable = kernel.usable(ranked);
            let planner = kernel.record.planner.clone();
            usable.sort_by_key(|c| Some(c.key()) == planner);
            match usable.into_iter().next() {
                None => notes.push("no reviewer with quota for the command screen; the pattern guard checked the audit's commands alone".to_owned()),
                Some(candidate) => {
                    let (screen, result) = audit::screen(&plan.goal, &fresh, &kernel.project, &candidate, &kernel.record.run_id, kernel.config.plan_timeout_s).await;
                    let model = candidate.candidate.model.clone().or_else(|| result.model.clone());
                    kernel.quota.record_result(&kernel.record.run_id, Some("audit"), &candidate.candidate.family, model.as_deref(), &result.usage_outcome(), Some("screen"), Some(&candidate.key()));
                    kernel.record.workers.entry("screen".into()).or_default().push(candidate.key());
                    kernel.emit_usage();
                    self.screened.scores.extend(screen.scores);
                    notes = screen.notes;
                }
            }
        }
        for note in &notes {
            if !kernel.record.warnings.contains(note) {
                kernel.record.warnings.push(note.clone());
            }
        }
        audit::Screen { scores: self.screened.scores.clone(), notes }
    }

    async fn audit_phase(&mut self, kernel: &mut Kernel<'_>) -> AuditReport {
        let plan = kernel.plan.clone().expect("a plan exists");
        let screen = self.screen_commands(kernel, &plan).await;
        let mut reviewer = None;
        if kernel.config.tier2 && !self.conformance_loop(kernel) {
            let ranked = kernel.rank("audit");
            reviewer = kernel.usable(ranked).into_iter().next();
        }
        let start = kernel.record.start_checkpoint.clone();
        let guard = audit::ScreenedGuard { base: self.audit_env.guard, screen: &screen };
        let screened_env = AuditEnv { checkpoints: self.audit_env.checkpoints, guard: &guard, environ: self.audit_env.environ.clone() };
        let mut report = audit::tier1_with_linter(&plan, &kernel.project, start.as_deref(), &screened_env, self.linter).await;
        if let Some(baseline) = self.baseline.as_ref().filter(|b| !b.failing.is_empty()) {
            crate::baseline::excuse(&mut report, &plan, baseline, &kernel.project, &screened_env).await;
        }
        report.screen_notes = screen.notes.clone();
        report.screened_out = audit::audit_commands(&plan)
            .into_iter()
            .filter_map(|c| screen.scores.get(&c).filter(|(risk, _)| *risk >= audit::GUARD_REFUSE).map(|(_, why)| format!("{c} — {why}")))
            .collect();
        if report.tier1_ok
            && let Some(candidate) = reviewer.as_ref()
        {
            report = audit::tier2(&plan, report, &kernel.project, start.as_deref(), candidate, &kernel.record.run_id, kernel.config.plan_timeout_s, self.audit_env.checkpoints).await;
        }
        if let (Some(result), Some(reviewer)) = (&report.tier2_result, &reviewer) {
            let model = reviewer.candidate.model.clone().or_else(|| result.model.clone());
            kernel.quota.record_result(&kernel.record.run_id, Some("audit"), &reviewer.candidate.family, model.as_deref(), &result.usage_outcome(), Some("audit"), Some(&reviewer.key()));
            kernel.record.workers.entry("audit".into()).or_default().push(reviewer.key());
            kernel.emit_usage();
        }
        kernel.record.audit = Some(report.to_json());
        self.last_report = Some(report.clone());
        report
    }

    fn conformance_candidate(&mut self, kernel: &mut Kernel<'_>) -> Option<Runnable> {
        let ranked = kernel.rank("plan");
        let planner = kernel.record.planner.clone();
        let found = planner.as_ref().and_then(|p| ranked.iter().find(|c| &c.key() == p)).cloned();
        if let Some(p) = found.as_ref().filter(|p| matches!(kernel.level(p), "ok" | "soft")) {
            return Some(p.clone());
        }
        let profile = kernel.roster.profile();
        let standard = 1;
        let mut usable: Vec<Runnable> = kernel.usable(ranked).into_iter().filter(|c| Some(c.key()) != planner && profile.get(&c.key()).map_or(standard, |p| p.0) == standard).collect();
        usable.sort_by(|a, b| profile.get(&a.key()).map_or(f64::INFINITY, |p| p.1).total_cmp(&profile.get(&b.key()).map_or(f64::INFINITY, |p| p.1)));
        let why = match &found {
            None => "is not ranked for planning".to_owned(),
            Some(p) => format!("is at pool level {}", kernel.level(p)),
        };
        let name = planner.unwrap_or_else(|| "(none)".into());
        match usable.into_iter().next() {
            None => {
                kernel.record.warnings.push(format!("conformance: planner {name} {why} and no usable standard-tier planner can stand in"));
                None
            }
            Some(stand_in) => {
                kernel.record.warnings.push(format!("conformance: planner {name} {why}; {} checks conformance instead", stand_in.key()));
                Some(stand_in)
            }
        }
    }

    fn final_state(&self, kernel: &Kernel<'_>) -> &'static str {
        if kernel.config.land == "review" { "to_review" } else { "done" }
    }

    async fn conformance_phase(&mut self, kernel: &mut Kernel<'_>) -> Option<Vec<String>> {
        let plan = kernel.plan.clone().expect("a plan exists");
        let start = kernel.record.start_checkpoint.clone();
        let report = match self.last_report.clone() {
            Some(r) => r,
            None => {
                let screen = self.screen_commands(kernel, &plan).await;
                audit::audit(&plan, &kernel.project, start.as_deref(), None, &kernel.record.run_id, &self.audit_env, kernel.config.plan_timeout_s, &screen).await
            }
        };
        let Some(candidate) = self.conformance_candidate(kernel) else {
            let final_state = self.final_state(kernel);
            self.transition(kernel, final_state, json!({"verdict": "accept(tier1)"}));
            return None;
        };
        let brief_text = kernel.record.research.as_ref().zip(self.research).map(|(b, r)| r.render(b));
        let prompt = audit::conformance_request(&plan, brief_text.as_deref(), &report, &kernel.project, start.as_deref(), kernel.checkpoints);
        let timeout = kernel.config.plan_timeout_s;
        let called = kernel.one_shot(Role::Plan, &candidate, &prompt, Some(audit::conformance_schema()), Vec::new(), timeout, "conformance").await;
        let (verdict, gaps, result) = audit::conformance_verdict(called);

        let items: Vec<String> = gaps.iter().map(|g: &Gap| format!("{}: {} ({})", g.reference, g.missing, g.severity)).collect();
        if let Some(audit_json) = kernel.record.audit.as_mut().and_then(Value::as_object_mut) {
            audit_json.insert("conformance".into(), if verdict.is_empty() { Value::Null } else { json!(verdict) });
            audit_json.insert("conformance_worker".into(), json!(candidate.key()));
            audit_json.insert("gaps".into(), json!(gaps));
            if let Some(scores) = result.structured.as_ref().and_then(|s| s.get("step_scores")).and_then(Value::as_array) {
                audit_json.insert("step_scores".into(), json!(scores.iter().filter(|s| s.is_object()).take(100).collect::<Vec<_>>()));
            }
        }
        if verdict.is_empty() {
            let problem = if result.status != "completed" { result.error_message.clone().unwrap_or_else(|| result.status.clone()) } else { "no usable verdict in the answer".to_owned() };
            kernel.record.warnings.push(format!("conformance check by {} unavailable ({problem}); accepted on the deterministic checks", candidate.key()));
            let final_state = self.final_state(kernel);
            self.transition(kernel, final_state, json!({"verdict": "accept(tier1)"}));
            return None;
        }
        match verdict.as_str() {
            "accept" => {
                let final_state = self.final_state(kernel);
                self.transition(kernel, final_state, json!({"verdict": "accept", "conformance": candidate.key()}));
                None
            }
            "replan" => {
                let reasons = if items.is_empty() { vec!["the conformance check asked for a new plan".to_owned()] } else { items };
                self.replan_or_fail(kernel, &reasons, "the conformance check asked for a new plan");
                Some(reasons)
            }
            _ => {
                kernel.record.rounds += 1;
                if kernel.record.rounds <= kernel.config.max_rounds {
                    self.transition(kernel, "execute", json!({"round": kernel.record.rounds, "gaps": items.iter().take(20).collect::<Vec<_>>()}));
                    self.fix(kernel, &items, true).await;
                    return None;
                }
                let why = format!("conformance gaps remained after {} round(s)", kernel.config.max_rounds);
                self.replan_or_fail(kernel, &items, &why);
                Some(items)
            }
        }
    }

    async fn combined_build_problem(&self, kernel: &Kernel<'_>) -> Option<String> {
        let command = self.step_check_command.clone().flatten()?;
        let problem = audit::build_check(&kernel.project, &command, 900.0, &self.audit_env.environ).await?;
        Some(format!("the combined change does not build (`{command}`):\n{problem}"))
    }

    async fn synthesize_phase(&mut self, kernel: &mut Kernel<'_>) {
        let plan = kernel.plan.clone().expect("a plan exists");
        let mut synthesis = kernel.record.synthesis.clone().unwrap_or_else(|| json!({"harvested": [], "conflicts": [], "problems": []}));
        let mut files: Vec<String> = synthesis.get("harvested").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
        for row in kernel.record.step_log.values().flatten() {
            files.extend(row.get("files_changed").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned));
        }
        files.sort();
        files.dedup();
        let mut problems = self.synthesis.map_or_else(Vec::new, |s| s.check(&kernel.project, &files));
        problems.extend(self.combined_build_problem(kernel).await);
        while !problems.is_empty() && kernel.record.synth_fixes < kernel.config.max_synth_fixes {
            kernel.record.synth_fixes += 1;
            kernel.emit(harness_protocol::RunEventKind::Synthesis, json!({"problems": problems.iter().take(30).collect::<Vec<_>>(), "fix": kernel.record.synth_fixes}));
            let step = Step {
                step_id: format!("synth-{}", kernel.record.synth_fixes),
                name: "Make the parallel steps fit together".into(),
                description: format!("Several steps of this plan were written in parallel, each in isolation. Their combined change has these problems; fix them (signatures, imports, names) without undoing what the steps did:\n- {}", problems.iter().take(30).cloned().collect::<Vec<_>>().join("\n- ")),
                file_scope: plan.scope_union().into_iter().map(str::to_owned).collect(),
                ..synthetic_step()
            };
            let result = self.execute_phase(kernel, "", Some(vec![step])).await;
            if matches!(result.status.as_str(), "paused" | "budget_exhausted" | "cancelled") {
                kernel.record.reason = result.reason.clone();
                self.transition(kernel, &result.status, json!({"reason": result.reason}));
                return;
            }
            problems = self.synthesis.map_or_else(Vec::new, |s| s.check(&kernel.project, &files));
            problems.extend(self.combined_build_problem(kernel).await);
        }
        synthesis["problems"] = json!(problems);
        kernel.record.synthesis = Some(synthesis);
        if !problems.is_empty() {
            kernel.record.warnings.push(format!("synthesis: {} problem(s) left for harden/audit: {}", problems.len(), problems.iter().take(3).cloned().collect::<Vec<_>>().join("; ")));
        }
        let next = if kernel.config.harden { "harden" } else { "audit" };
        self.transition(kernel, next, json!({"synthesized": files.len(), "problems": problems.len()}));
    }

    async fn fix(&mut self, kernel: &mut Kernel<'_>, items: &[String], from_conformance: bool) {
        let plan = kernel.plan.clone().expect("a plan exists");
        let (step_id, name, found, after) = if from_conformance {
            (format!("gap-{}", kernel.record.rounds), "Close the conformance gaps", "The conformance check of the completed plan found these gaps. Close them without undoing the rest:\n- ", if kernel.config.harden { "harden" } else { "audit" })
        } else {
            (format!("fix-{}", kernel.record.drift_retries), "Fix what the audit found", "The audit of the completed plan found these problems. Fix them without undoing the rest:\n- ", "audit")
        };
        let step = Step {
            step_id: step_id.clone(),
            name: name.into(),
            description: format!("{found}{}", items.iter().take(30).cloned().collect::<Vec<_>>().join("\n- ")),
            file_scope: plan.scope_union().into_iter().map(str::to_owned).collect(),
            ..synthetic_step()
        };
        let result = self.execute_phase(kernel, "", Some(vec![step])).await;
        match result.status.as_str() {
            "completed" => self.transition(kernel, after, json!({"fix": step_id})),
            "paused" | "budget_exhausted" | "cancelled" => {
                kernel.record.reason = result.reason.clone();
                self.transition(kernel, &result.status, json!({"reason": result.reason}));
            }
            _ => self.transition(kernel, after, json!({"fix": step_id, "fix_failed": result.reason})),
        }
    }

    /// Runs the plan's command checks once on the untouched project, through the same screen the audit uses, so a
    /// test that already fails is not taken for the workers' drift. Skipped once any step has run.
    async fn take_baseline(&mut self, kernel: &mut Kernel<'_>) {
        let Some(plan) = kernel.plan.clone() else { return };
        if self.baseline.is_some() || plan.steps.iter().any(|s| s.status != "pending") || audit::audit_commands(&plan).is_empty() {
            return;
        }
        let screen = self.screen_commands(kernel, &plan).await;
        let guard = audit::ScreenedGuard { base: self.audit_env.guard, screen: &screen };
        let env = AuditEnv { checkpoints: self.audit_env.checkpoints, guard: &guard, environ: self.audit_env.environ.clone() };
        let baseline = crate::baseline::run(&plan, &kernel.project, &env).await;
        for (command, names) in &baseline.failing {
            let names = names.iter().take(8).cloned().collect::<Vec<_>>().join(", ");
            kernel.record.warnings.push(format!("before the work, `{command}` already fails: {names}"));
        }
        self.baseline = Some(baseline);
    }

    async fn execute_state(&mut self, kernel: &mut Kernel<'_>, feedback: &mut Vec<String>) {
        self.take_baseline(kernel).await;
        let result = self.execute_phase(kernel, "", None).await;
        let cancel_now = kernel.controls.as_ref().and_then(|c| c.pending());
        if result.status == "completed" && !result.harvested.is_empty() {
            let mut harvested = result.harvested.clone();
            harvested.sort();
            harvested.dedup();
            let mut conflicts = result.conflicts.clone();
            conflicts.sort();
            conflicts.dedup();
            let count = harvested.len();
            kernel.record.synthesis = Some(json!({"harvested": harvested, "conflicts": conflicts, "problems": []}));
            self.transition(kernel, "synthesize", json!({"harvested": count}));
        } else if result.status == "completed" {
            let next = if kernel.config.harden { "harden" } else { "audit" };
            self.transition(kernel, next, json!({}));
        } else if let (true, Some(req)) = (result.status == "cancelled", cancel_now) {
            self.cancel(kernel, &req);
        } else if matches!(result.status.as_str(), "paused" | "budget_exhausted" | "cancelled") {
            kernel.record.reason = result.reason.clone();
            if result.status == "paused" && result.reason == "paused by the person" {
                kernel.record.resume_state = Some("execute".into());
                if let Some(c) = &kernel.controls {
                    c.clear();
                }
            }
            let packet = result.last_packet.as_ref().map(|p| p.handoff_id.clone());
            self.transition(kernel, &result.status, json!({"reason": result.reason, "handoff": packet}));
        } else if kernel.plan.as_ref().is_some_and(|p| p.steps.iter().any(|s| s.status == "completed")) && kernel.record.recoveries < kernel.config.max_step_recoveries {
            kernel.record.recoveries += 1;
            let failed = kernel.plan.as_ref().and_then(|p| p.steps.iter().find(|s| s.status == "failed")).map(|s| s.step_id.clone());
            kernel.recovery_note = format!(
                "Earlier attempts at this step failed: {}\nWork in several SMALL edits instead of one large one — a long file written in a single reply is what ran out of room before; create it in pieces. Shell commands may be refused here: do not spend your turn on them.",
                result.reason.chars().take(400).collect::<String>()
            );
            self.transition(kernel, "execute", json!({"recovery": kernel.record.recoveries, "step": failed, "reason": result.reason.chars().take(300).collect::<String>()}));
        } else {
            self.replan_or_fail(kernel, std::slice::from_ref(&result.reason), "execution failed");
            *feedback = vec![result.reason];
        }
    }

    async fn keep_for_review(&mut self, kernel: &mut Kernel<'_>, report: &AuditReport, items: &[String]) -> bool {
        if !kernel.config.keep_for_review || !report.out_of_scope.is_empty() || report.changed.is_empty() {
            return false;
        }
        let failed = report.checks.iter().filter(|c| !c.ok).count();
        if failed == 0 || failed * 3 > report.checks.len() || self.combined_build_problem(kernel).await.is_some() {
            return false;
        }
        let failing: Vec<String> = report.failures().into_iter().take(5).map(|f| f.lines().next().unwrap_or("").chars().take(200).collect()).collect();
        kernel.record.reason = format!("kept for review: {failed} of {} checks still fail after the retries: {}", report.checks.len(), failing.join("; "));
        kernel.record.warnings.push(format!("the change was kept in the project, not restored: it builds and {} of {} checks pass. Review it; failing: {}", report.checks.len() - failed, report.checks.len(), failing.join("; ")));
        self.transition(kernel, "to_review", json!({"kept": true, "failed_checks": failed, "checks": report.checks.len(), "items": items.iter().take(20).collect::<Vec<_>>()}));
        true
    }

    async fn audit_state(&mut self, kernel: &mut Kernel<'_>, feedback: &mut Vec<String>) {
        let report = self.audit_phase(kernel).await;
        if report.tier1_ok && self.conformance_loop(kernel) {
            self.transition(kernel, "conformance", json!({"checks": report.checks.len()}));
            return;
        }
        let accepted = report.tier1_ok && (report.verdict == "accept" || ((!report.tier2_used || report.tier2_error.is_some()) && !report.ambiguous));
        if report.tier1_ok && report.tier2_used && report.tier2_error.is_some() {
            kernel.record.warnings.push(format!("tier 2 audit unavailable ({}); accepted on the deterministic checks", report.tier2_error.clone().unwrap_or_default()));
        }
        if accepted {
            let verdict = if report.verdict.is_empty() { "accept(tier1)".to_owned() } else { report.verdict.clone() };
            let final_state = self.final_state(kernel);
            self.transition(kernel, final_state, json!({"verdict": verdict}));
        } else if report.tier1_ok && report.verdict == "replan" {
            self.replan_or_fail(kernel, &report.items, "the auditor asked for a new plan");
            *feedback = report.items.clone();
        } else {
            let items: Vec<String> = report.failures().into_iter().chain(report.items.iter().cloned()).chain(report.warnings.iter().cloned()).collect();
            if let Some(missing) = report.missing_tools().filter(|_| !report.tier1_ok) {
                let mut missing = missing;
                missing.dedup();
                self.fail(kernel, &format!("the checks cannot run here: {} is not installed. Install it or change the definition of done, then run again; no edit can fix this", missing.join(", ")));
                return;
            }
            if !report.tier1_ok || report.verdict == "drift" || report.ambiguous {
                if kernel.record.drift_retries < kernel.config.max_drift_retries {
                    kernel.record.drift_retries += 1;
                    self.transition(kernel, "execute", json!({"drift_retry": kernel.record.drift_retries, "items": items.iter().take(20).collect::<Vec<_>>()}));
                    self.fix(kernel, &items, false).await;
                    return;
                }
                if kernel.record.replans >= kernel.config.max_replans && self.keep_for_review(kernel, &report, &items).await {
                    return;
                }
                self.replan_or_fail(kernel, &items, "drift persisted after the retries");
                *feedback = items;
            } else {
                let verdict = if report.verdict.is_empty() { "''".to_owned() } else { format!("'{}'", report.verdict) };
                self.fail(kernel, &format!("the audit gave no usable verdict ({verdict})"));
            }
        }
    }
}

impl PhasePipeline for CodingPipeline<'_> {
    fn initial_state(&self, record: &RunRecord, config: &RunConfig) -> String {
        if record.plan.is_some() {
            record.state.clone()
        } else if (record.history.is_empty() && config.research) || record.state == "research" {
            "research".to_owned()
        } else {
            "plan".to_owned()
        }
    }

    fn on_transition(&self, record: &RunRecord, home: &Path) {
        render_artifacts(home, record, self.research);
    }

    fn step<'a>(&'a mut self, kernel: &'a mut Kernel<'_>, state: &'a str, feedback: &'a mut Vec<String>) -> LocalBoxFuture<'a, bool> {
        Box::pin(async move {
            match state {
                "research" => self.research_phase(kernel).await,
                "plan" => {
                    if !self.plan_phase(kernel, feedback).await {
                        let reason = kernel.record.reason.clone();
                        self.fail(kernel, &reason);
                    }
                }
                "execute" => self.execute_state(kernel, feedback).await,
                "synthesize" => self.synthesize_phase(kernel).await,
                "harden" => {
                    self.harden_phase(kernel).await;
                    if kernel.config.review {
                        self.review_phase(kernel).await;
                    }
                    self.transition(kernel, "audit", json!({}));
                }
                "audit" => self.audit_state(kernel, feedback).await,
                "conformance" => {
                    if let Some(reasons) = self.conformance_phase(kernel).await {
                        *feedback = reasons;
                    }
                }
                _ => return false,
            }
            true
        })
    }

    fn on_finish(&mut self, kernel: &mut Kernel<'_>) {
        let held_for_review = kernel.record.history.last().and_then(|h| h.get("reason")).and_then(Value::as_str) == Some("plan_review");
        if kernel.record.state == "paused" && (kernel.record.reason.is_empty() || held_for_review) {
            return;
        }
        if let Some(lessons) = &mut self.lessons
            && let Err(e) = lessons.record_lessons(&kernel.record)
        {
            kernel.record.warnings.push(format!("could not save what this run learned: {e}"));
        }
    }
}

/// Everything the coding machine needs from the world besides its goal.
pub struct CodingWorld<'a> {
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
    pub observers: Vec<Arc<dyn Observer>>,
    pub controls: Option<Arc<dyn RunControls>>,
    pub isolation: Option<Arc<dyn Isolation>>,
    pub home: PathBuf,
    pub linter: Option<&'a dyn ErgonomicsLinter>,
    pub lessons: Option<Box<dyn LessonHook>>,
    pub bus_factory: Option<BusFactory>,
}

/// Convenience machine composing [`Kernel`] with [`CodingPipeline`].
pub struct CodingMachine<'a> {
    pub kernel: Kernel<'a>,
    pub pipeline: CodingPipeline<'a>,
}

impl<'a> Deref for CodingMachine<'a> {
    type Target = Kernel<'a>;
    fn deref(&self) -> &Self::Target {
        &self.kernel
    }
}

impl<'a> DerefMut for CodingMachine<'a> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.kernel
    }
}

impl<'a> CodingMachine<'a> {
    pub fn new(goal: &str, project: &str, config: RunConfig, world: CodingWorld<'a>, run_id: Option<&str>, task_class: Option<&str>, session_id: Option<&str>) -> Self {
        let kernel_world = KernelWorld {
            roster: world.roster,
            runs: world.runs,
            events: world.events,
            handoffs: world.handoffs,
            quota: world.quota,
            checkpoints: world.checkpoints,
            on_event: world.on_event,
            observers: world.observers,
            controls: world.controls,
            isolation: world.isolation,
            home: world.home,
        };
        let kernel = Kernel::new(goal, project, config, kernel_world, run_id, task_class, session_id);
        let mut pipeline = CodingPipeline::new(world.audit_env, world.research, world.synthesis);
        pipeline.linter = world.linter;
        pipeline.lessons = world.lessons;
        pipeline.bus_factory = world.bus_factory;
        Self { kernel, pipeline }
    }

    pub fn with_record(record: RunRecord, config: RunConfig, world: CodingWorld<'a>) -> Self {
        let kernel_world = KernelWorld {
            roster: world.roster,
            runs: world.runs,
            events: world.events,
            handoffs: world.handoffs,
            quota: world.quota,
            checkpoints: world.checkpoints,
            on_event: world.on_event,
            observers: world.observers,
            controls: world.controls,
            isolation: world.isolation,
            home: world.home,
        };
        let kernel = Kernel::with_record(record, config, kernel_world);
        let mut pipeline = CodingPipeline::new(world.audit_env, world.research, world.synthesis);
        pipeline.linter = world.linter;
        pipeline.lessons = world.lessons;
        pipeline.bus_factory = world.bus_factory;
        Self { kernel, pipeline }
    }

    pub async fn run(&mut self) -> &RunRecord {
        self.kernel.run_with(&mut self.pipeline).await
    }

    pub fn interrupted(&mut self) {
        let (home, research) = (self.kernel.home.clone(), self.pipeline.research);
        self.kernel.interrupted_with(&|r| render_artifacts(&home, r, research));
    }
}

pub async fn resume(run_id: &str, config: RunConfig, world: CodingWorld<'_>, allow_weaker: bool) -> Result<Option<RunRecord>, ConfigDrift> {
    let Some(record) = load(world.runs, run_id) else { return Ok(None) };
    if TERMINAL.contains(&record.state.as_str()) {
        return Ok(Some(record));
    }
    let drift = config_drift(&record, &config);
    if !drift.weakened.is_empty() && !allow_weaker {
        return Err(drift);
    }
    let mut machine = CodingMachine::with_record(record, config, world);
    machine.run().await;
    Ok(Some(machine.kernel.record))
}

fn synthetic_step() -> Step {
    Step {
        step_id: String::new(),
        name: String::new(),
        description: String::new(),
        file_scope: Vec::new(),
        risk: "edits_files".into(),
        checkpoint_hash: None,
        rollback_policy: "rollback_checkpoint".into(),
        status: "pending".into(),
        worker: None,
        attempts: 0,
        grounded_in: Vec::new(),
        complexity: "medium".into(),
        depends_on: Vec::new(),
        last_event_at: None,
        blocked_reason: None,
        blocked_until: None,
        behavior: String::new(),
        because: String::new(),
        lane: None,
    }
}

/// `ranked` reordered so each family's best comes before any family's second.
pub fn across_families(ranked: Vec<Runnable>) -> Vec<Runnable> {
    let mut rounds: Vec<Vec<Runnable>> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for c in ranked {
        let n = seen.entry(c.candidate.family.clone()).or_insert(0);
        if rounds.len() <= *n {
            rounds.push(Vec::new());
        }
        rounds[*n].push(c);
        *n += 1;
    }
    rounds.into_iter().flatten().collect()
}
