//! A step's brief (harness RFC M8c): what the orchestrator tells the board a step was asked to do, built only from
//! plan fields, never written by a model. Task (description and observable behavior), Guardrails (role, whether it
//! may edit, its file scope) and Definition of Done (the criteria commands).

use crate::plan::{Criterion, Step};

/// The brief text. Deterministic: the same step and criteria give the same bytes.
pub fn brief(step: &Step, role: &str, read_only: bool, criteria: &[Criterion]) -> String {
    let mut out = format!("Brief for {}: {}\n\nTask\n  {}\n", step.step_id, one_line(&step.name), indent(&step.description));
    if !step.behavior.trim().is_empty() {
        out.push_str(&format!("  Observable when done: {}\n", indent(&step.behavior)));
    }
    out.push_str(&format!("\nGuardrails\n  Role: {role} ({})\n", if read_only { "reads only" } else { "may edit its scope" }));
    if step.file_scope.is_empty() {
        out.push_str("  File scope: none\n");
    } else {
        out.push_str(&format!("  File scope: {}\n", step.file_scope.join(", ")));
    }
    out.push_str("\nDefinition of Done\n");
    let commands: Vec<&Criterion> = criteria.iter().filter(|c| !c.target.trim().is_empty()).collect();
    if commands.is_empty() {
        out.push_str("  No criteria commands; the step's result and checks decide.\n");
    }
    for c in commands {
        out.push_str(&format!("  - {}: `{}` exits {}\n", c.id, one_line(&c.target), c.expected_exit_code));
    }
    out
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn indent(text: &str) -> String {
    text.trim().lines().map(str::trim_end).collect::<Vec<_>>().join("\n  ")
}
