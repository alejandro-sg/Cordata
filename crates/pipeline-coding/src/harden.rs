//! HARDEN: a reviewer runs the plan's acceptance commands and fixes real failures inside the scope.
//!
//! **Who reviews (audit H9).** The reviewer's mandate begins with running the tests, so a worker that cannot run
//! commands (agy headless) is never given a review. In order: a command-capable worker from a model family that
//! executed nothing; else a command-capable worker of an executor's family on a model no executor used; else harden is
//! skipped with a warning that says why.

use std::collections::HashSet;
use std::path::Path;

use harness_orchestra::kernel::Kernel;
use harness_orchestra::roster::Runnable;
use harness_orchestra::types::Role;
use harness_security::redact;
use serde_json::{Value, json};

use crate::audit;
use crate::phases::CodingPipeline;

/// The model a candidate runs, without its effort: two efforts of one model are the same reviewer.
fn model_of(c: &Runnable) -> String {
    format!("{}:{}", c.candidate.family, c.candidate.model.as_deref().unwrap_or("default"))
}

/// The reviewer for harden, or why there is none.
pub(crate) fn pick_reviewer(families: &HashSet<String>, used_models: &HashSet<String>, other_family: &[Runnable], any_family: &[Runnable]) -> Result<Runnable, String> {
    if let Some(c) = other_family.iter().find(|c| !families.contains(&c.candidate.model_family) && c.worker.can_run_commands()) {
        return Ok(c.clone());
    }
    if let Some(c) = any_family.iter().find(|c| families.contains(&c.candidate.model_family) && !used_models.contains(&model_of(c)) && c.worker.can_run_commands()) {
        return Ok(c.clone());
    }
    let mut names: Vec<&String> = families.iter().collect();
    names.sort();
    let names = names.into_iter().cloned().collect::<Vec<_>>().join(", ");
    let blind: Vec<String> = other_family.iter().filter(|c| !families.contains(&c.candidate.model_family) && !c.worker.can_run_commands()).map(Runnable::key).collect();
    Err(if blind.is_empty() {
        format!("harden skipped: no reviewer from a model family other than the executors' ({names}) is enabled and has quota, and no other model of theirs that can run commands")
    } else {
        format!(
            "harden skipped: no reviewer from a model family other than the executors' ({names}) can run the acceptance commands ({} cannot run commands), and no other model of theirs can",
            blind.join(", ")
        )
    })
}

impl CodingPipeline<'_> {
    pub(crate) async fn harden_phase(&mut self, kernel: &mut Kernel<'_>) {
        let plan = kernel.plan.clone().expect("a plan exists");
        let families = self.executor_families(kernel);
        let used_models: HashSet<String> = {
            let used: HashSet<String> = kernel.record.workers_of("execute").iter().cloned().collect();
            kernel.rank("execute").iter().filter(|c| used.contains(&c.key())).map(model_of).collect()
        };
        let class = kernel.record.task_class.clone();
        let ranked = kernel.roster.rank("harden", &class, &families);
        let other_family = kernel.usable(ranked);
        let ranked_all = kernel.roster.rank("harden", &class, &HashSet::new());
        let any_family = kernel.usable(ranked_all);
        let candidate = match pick_reviewer(&families, &used_models, &other_family, &any_family) {
            Ok(c) => c,
            Err(why) => {
                kernel.record.warnings.push(why);
                return;
            }
        };
        if families.contains(&candidate.candidate.model_family) {
            kernel.record.warnings.push(format!("harden by {}: no reviewer from another model family can run commands; a model the executors did not use reviews instead", candidate.key()));
        }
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
        // What the reviewer did, for the lead's hand-in (H7).
        kernel.record.step_log.entry("harden".into()).or_default().push(json!({
            "worker": candidate.key(), "status": if bad { "discarded" } else { result.status.as_str() }, "files_changed": result.files_changed,
            "summary": redact::scrub(&result.raw_output.chars().take(1500).collect::<String>()).0,
        }));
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
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use futures::future::BoxFuture;
    use harness_orchestra::roster::{Candidate, Runnable};
    use harness_orchestra::worker::{EventSink, TaskPacket, Worker, WorkerResult};

    use super::pick_reviewer;

    struct W(bool);
    impl Worker for W {
        fn worker_id(&self) -> &str {
            "w"
        }
        fn run<'a>(&'a self, _: TaskPacket, _: EventSink) -> BoxFuture<'a, WorkerResult> {
            Box::pin(async { WorkerResult::new("w", "completed") })
        }
        fn cancel<'a>(&'a self, _: &'a str) -> BoxFuture<'a, bool> {
            Box::pin(async { true })
        }
        fn can_run_commands(&self) -> bool {
            self.0
        }
    }

    fn c(family: &str, model: &str, vendor: &str, shell: bool) -> Runnable {
        Runnable { candidate: Candidate { worker_id: family.into(), family: family.into(), model: Some(model.into()), effort: None, model_family: vendor.into() }, worker: Arc::new(W(shell)) }
    }

    #[test]
    fn a_reviewer_that_cannot_run_the_tests_is_never_chosen() {
        let families: HashSet<String> = ["anthropic".to_owned()].into();
        let used: HashSet<String> = ["claude_code:opus".to_owned()].into();
        let gemini = c("antigravity", "gemini", "google", false);
        let grok = c("grok_build", "grok", "xai", true);
        let sonnet = c("claude_code", "sonnet", "anthropic", true);
        let opus = c("claude_code", "opus", "anthropic", true);

        // Another family that can run commands comes first, even ranked behind one that cannot.
        let pick = pick_reviewer(&families, &used, &[gemini.clone(), grok.clone()], &[gemini.clone(), grok, sonnet.clone()]).unwrap();
        assert_eq!(pick.key(), "grok_build:grok");
        // Else the executors' family on a model they did not use.
        let pick = pick_reviewer(&families, &used, std::slice::from_ref(&gemini), &[gemini.clone(), opus.clone(), sonnet]).unwrap();
        assert_eq!(pick.key(), "claude_code:sonnet");
        // Else nothing, and the warning says why.
        let why = pick_reviewer(&families, &used, std::slice::from_ref(&gemini), &[gemini.clone(), opus]).err().expect("no reviewer");
        assert!(why.starts_with("harden skipped:") && why.contains("antigravity:gemini cannot run commands"), "{why}");
    }
}
