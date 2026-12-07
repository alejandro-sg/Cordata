//! What a run leaves for a person to read: the walkthrough (from the record, no model writes it) and the run's
//! artifacts folder (research, plan, walkthrough).

use std::path::Path;

use harness_orchestra::kernel::artifacts_dir;
use harness_orchestra::plan::Plan;
use harness_orchestra::record::RunRecord;
use serde_json::Value;

use crate::research::Research;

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
