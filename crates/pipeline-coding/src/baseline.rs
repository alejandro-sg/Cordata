//! The plan's command checks, run once before any step: what already failed is not the workers' doing.
//!
//! A check that fails after the work is excused only when every test it names as failing also failed before the work,
//! and the run that says so was complete. `cargo test` stops at the first failing test binary, so a fail-fast run can
//! hide a new failure behind an old one; for a plain `cargo test …` both runs use `--no-fail-fast`, and a check whose
//! output was cut short that way is never excused. Nothing is excused when no test names can be read.

use std::collections::{BTreeSet, HashMap};

use harness_orchestra::Plan;

use crate::audit::{self, AuditEnv, AuditReport};

/// The failing test names each command printed before the work, keyed by the plan's command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Baseline {
    pub failing: HashMap<String, BTreeSet<String>>,
}

/// The commands the baseline runs: command and test criteria, then the verifier commands.
fn commands(plan: &Plan) -> Vec<(String, f64, i64)> {
    let criteria = plan.acceptance_criteria.iter().filter(|c| matches!(c.kind.as_str(), "command" | "test")).map(|c| (c.target.clone(), c.timeout_s, c.expected_exit_code));
    let verifiers = plan.verifier_commands.iter().map(|c| (c.clone(), 300.0, 0));
    let mut seen = std::collections::HashSet::new();
    criteria.chain(verifiers).filter(|(c, _, _)| !c.trim().is_empty() && seen.insert(c.clone())).collect()
}

/// `cargo test …` with `--no-fail-fast`, when the command is that alone (no shell operators to misplace it around).
pub fn complete(command: &str) -> String {
    let plain = !command.contains(|c: char| ";&|`$<>()\n".contains(c));
    match command.trim_start().strip_prefix("cargo test") {
        Some(rest) if plain && !command.contains("--no-fail-fast") && (rest.is_empty() || rest.starts_with(' ')) => format!("cargo test --no-fail-fast{rest}"),
        _ => command.to_owned(),
    }
}

/// A fail-fast `cargo test` that stopped at a failing binary, leaving the rest unrun.
fn cut_short(command: &str, output: &str) -> bool {
    !command.contains("--no-fail-fast") && output.contains("to rerun pass")
}

/// Test names a failed run printed: cargo's `test NAME ... FAILED` and its closing `failures:` list, pytest's
/// `FAILED path::name`.
pub fn failing_tests(output: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut in_list = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(name) = trimmed.strip_prefix("test ").and_then(|r| r.strip_suffix(" ... FAILED")) {
            names.insert(name.trim().to_owned());
        } else if let Some(rest) = trimmed.strip_prefix("FAILED ") {
            names.insert(rest.split(" - ").next().unwrap_or(rest).trim().to_owned());
        }
        if trimmed == "failures:" {
            in_list = true;
        } else if in_list && (trimmed.is_empty() || trimmed.starts_with("test result:")) {
            in_list = false;
        } else if in_list && line.starts_with("    ") && !trimmed.starts_with("----") && !trimmed.contains(' ') {
            names.insert(trimmed.to_owned());
        }
    }
    names
}

/// The screen scores the plan's command as written; `--no-fail-fast` added to it must not slip past that score.
fn refused(command: &str, root: &str, env: &AuditEnv<'_>) -> bool {
    env.guard.score(command, root).0 >= audit::GUARD_REFUSE
}

/// Runs every command once, through `env`'s guard. Only failing runs with readable test names are kept.
pub async fn run(plan: &Plan, root: &str, env: &AuditEnv<'_>) -> Baseline {
    run_cached(plan, root, env, None).await
}

/// [`run`], remembering in `cache` what passed: the audit then does not run a command again on a tree the work left
/// unchanged (H4). A complete run (`--no-fail-fast`) that passed vouches for the plan's own command too.
pub async fn run_cached(plan: &Plan, root: &str, env: &AuditEnv<'_>, cache: Option<&crate::checks::CheckCache>) -> Baseline {
    let mut baseline = Baseline::default();
    for (command, timeout_s, expected) in commands(plan) {
        if refused(&command, root, env) {
            continue;
        }
        let full = complete(&command);
        let (ok, detail) = crate::checks::run_command(cache, root, &full, env.guard, timeout_s, expected, &env.environ).await;
        if let Some(cache) = cache.filter(|_| ok && expected == 0 && full != command) {
            cache.vouch_command(&command, expected, root).await;
        }
        let names = failing_tests(&detail);
        if !ok && !names.is_empty() {
            baseline.failing.insert(command, names);
        }
    }
    baseline
}

/// The checks of `report` that failed only on tests already failing before the work: re-run complete when the audit
/// run was cut short, then passed with a note and a warning. Returns the ids excused.
pub async fn excuse(report: &mut AuditReport, plan: &Plan, baseline: &Baseline, root: &str, env: &AuditEnv<'_>) -> Vec<String> {
    let targets: HashMap<String, (&str, f64, i64)> = plan
        .acceptance_criteria
        .iter()
        .map(|c| (c.id.clone(), (c.target.as_str(), c.timeout_s, c.expected_exit_code)))
        .chain(plan.verifier_commands.iter().enumerate().map(|(i, c)| (format!("verifier-{}", i + 1), (c.as_str(), 300.0, 0))))
        .collect();
    let mut excused = Vec::new();
    for check in report.checks.iter_mut().filter(|c| !c.ok && matches!(c.kind.as_str(), "command" | "test" | "verifier")) {
        let Some(&(command, timeout_s, expected)) = targets.get(check.id.as_str()) else { continue };
        let Some(before) = baseline.failing.get(command) else { continue };
        let mut detail = check.detail.clone();
        if cut_short(command, &detail) {
            if complete(command) == command || refused(command, root, env) {
                continue; // cut short and cannot be run in full: a new failure may hide behind the old one
            }
            let (ok, full) = audit::run_command(root, &complete(command), env.guard, timeout_s, expected, &env.environ).await;
            if ok {
                continue; // passes when run in full: leave the fail-fast result to the normal path
            }
            detail = full;
        }
        let after = failing_tests(&detail);
        if after.is_empty() || !after.is_subset(before) {
            continue;
        }
        let names = after.iter().cloned().collect::<Vec<_>>().join(", ");
        check.ok = true;
        check.detail = format!("pre-existing: {names} failed before the work too; not counted\n{}", check.detail);
        report.warnings.push(format!("{}: {names} already failed before the plan started; excused", check.id));
        excused.push(check.id.clone());
    }
    if !excused.is_empty() {
        report.ambiguous = true;
        report.tier1_ok = report.checks.iter().all(|c| c.ok);
    }
    excused
}

#[cfg(test)]
mod tests {
    use super::*;

    const CARGO: &str = "running 3 tests\ntest a::ok ... ok\ntest remote::remote_run_sync ... FAILED\n\nfailures:\n\n---- remote::remote_run_sync stdout ----\npanicked\n\nfailures:\n    remote::remote_run_sync\n    other::flaky\n\ntest result: FAILED. 1 passed; 2 failed\nerror: test failed, to rerun pass `-p cordata-run --test remote`";

    #[test]
    fn failing_test_names_are_read_from_cargo_and_pytest() {
        let names: Vec<String> = failing_tests(CARGO).into_iter().collect();
        assert_eq!(names, ["other::flaky", "remote::remote_run_sync"]);
        let py = failing_tests("FAILED tests/test_x.py::test_y - AssertionError\n1 failed");
        assert_eq!(py.into_iter().collect::<Vec<_>>(), ["tests/test_x.py::test_y"]);
        assert!(failing_tests("exit 1 (expected 0) in 0.1s\nerror[E0425]: cannot find value").is_empty());
    }

    struct NoCheckpoints;
    impl harness_orchestra::Checkpoints for NoCheckpoints {
        fn take(&self, _: &std::path::Path, _: &str, _: &str, _: &str) -> harness_orchestra::Snapshot {
            harness_orchestra::Snapshot { ok: false, id: None, reason: String::new() }
        }
        fn restore(&self, _: &std::path::Path, _: &str, _: Option<&[String]>, _: &str) -> harness_orchestra::RestoreReport {
            harness_orchestra::RestoreReport::default()
        }
        fn diff_since(&self, _: &std::path::Path, _: &str, _: Option<&[String]>) -> (String, String) {
            (String::new(), String::new())
        }
    }

    /// Under real Seatbelt: a test failing before and after is excused; a new failing test beside it is not.
    #[tokio::test]
    async fn an_old_failure_is_excused_and_a_new_one_is_not() {
        if !sandbox_seatbelt::chat::available() {
            eprintln!("skipped: no Seatbelt here");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap().to_string_lossy().into_owned();
        std::fs::write(dir.path().join("t.sh"), "echo 'test old ... FAILED'\n[ -f new ] && echo 'test new ... FAILED'\nexit 1\n").unwrap();
        let plan = Plan::from_json(&serde_json::json!({
            "plan_id": "p", "goal": "g",
            "acceptance_criteria": [{"id": "ac1", "type": "command", "description": "tests", "target": "sh t.sh"}],
        }))
        .unwrap();
        let environ: HashMap<String, String> = harness_security::env::vars().into_iter().filter(|(k, _)| k == "PATH" || k == "HOME").collect();
        let env = AuditEnv { checkpoints: &NoCheckpoints, guard: &audit::PatternGuard, environ };
        let baseline = run(&plan, &root, &env).await;
        assert_eq!(baseline.failing["sh t.sh"].iter().collect::<Vec<_>>(), ["old"]);

        let mut report = audit::tier1(&plan, &root, None, &env).await;
        assert!(!report.tier1_ok);
        assert_eq!(excuse(&mut report, &plan, &baseline, &root, &env).await, ["ac1"]);
        assert!(report.tier1_ok && report.ambiguous, "{report:?}");

        std::fs::write(dir.path().join("new"), "").unwrap();
        let mut report = audit::tier1(&plan, &root, None, &env).await;
        assert!(excuse(&mut report, &plan, &baseline, &root, &env).await.is_empty());
        assert!(!report.tier1_ok, "a new failure still fails the audit");
    }

    #[test]
    fn only_a_plain_cargo_test_is_made_complete() {
        assert_eq!(complete("cargo test -p cordata-run"), "cargo test --no-fail-fast -p cordata-run");
        assert_eq!(complete("cargo test"), "cargo test --no-fail-fast");
        assert_eq!(complete("cargo test --no-fail-fast -p x"), "cargo test --no-fail-fast -p x");
        assert_eq!(complete("cargo test -p x && echo ok"), "cargo test -p x && echo ok");
        assert_eq!(complete("cargo testing"), "cargo testing");
        assert_eq!(complete("make test"), "make test");
        assert!(cut_short("cargo test -p x", CARGO));
        assert!(cut_short("cargo test -p x && echo ok", CARGO), "cut short even when it cannot be completed");
        assert!(!cut_short("cargo test --no-fail-fast -p x", CARGO));
    }
}
