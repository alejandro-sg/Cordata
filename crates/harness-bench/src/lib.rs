//! `harness-bench`: the hermetic baseline of the harness RFC (milestone M0). A scripted provider replays synthetic
//! tasks offline, with no model and no key, and records:
//!
//! * tokens per completed task (failed tasks apart),
//! * prefix bytes and prefix breaks across requests,
//! * answer coverage of the repo map at 1,024 and 4,096 tokens (code-word and doc-word questions),
//! * code-word MRR of the repo map with the embedder off.
//!
//! `cargo run -p harness-bench -- --write bench/baseline.json` records; `--check bench/baseline.json` recomputes and
//! fails on any difference. Everything measured is deterministic, so a difference is a change in behaviour.

pub mod fixtures;
pub mod replay;
pub mod repo;
pub mod shunt;
pub mod timing;

use serde::{Deserialize, Serialize};

/// Bumped when the baseline's shape changes.
pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Baseline {
    pub schema_version: u32,
    pub fixture_version: u32,
    pub model: String,
    pub tasks_passed: usize,
    pub tasks_failed: usize,
    /// Mean input plus output tokens over passed tasks.
    pub tokens_per_task: f64,
    /// Input plus output tokens spent on failed tasks, in all.
    pub tokens_failed: usize,
    pub requests: usize,
    pub prefix_bytes_per_request: f64,
    pub prefix_breaks: usize,
    pub coverage_1024: f64,
    pub coverage_4096: f64,
    pub mrr_code_words: f64,
    /// MRR of the harder, doc-word questions (embedder off).
    pub mrr_described: f64,
    pub ranks: Vec<usize>,
    pub ranks_described: Vec<usize>,
    pub per_task: Vec<replay::TaskCost>,
}

fn round4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0
}

/// Runs the whole bench in a fresh temporary folder.
pub fn measure() -> std::io::Result<Baseline> {
    let dir = tempfile::tempdir()?;
    let project = dir.path().join("project");
    let offload = dir.path().join("offloaded");
    fixtures::write_project(&project)?;
    let per_task: Vec<_> = fixtures::TASKS.iter().map(|t| replay::replay(t, &project, &offload)).collect();
    let passed: Vec<_> = per_task.iter().filter(|t| t.passed).collect();
    let spent = |t: &&replay::TaskCost| t.input_tokens + t.output_tokens;
    let requests = per_task.iter().map(|t| t.requests).sum::<usize>();
    let map = repo::map(&project);
    let ranks = repo::ranks(&map, fixtures::QUESTIONS);
    let ranks_described = repo::ranks(&map, fixtures::DESCRIBED);
    let all: Vec<repo::Question> = fixtures::QUESTIONS.iter().chain(fixtures::DESCRIBED).copied().collect();
    Ok(Baseline {
        schema_version: SCHEMA_VERSION,
        fixture_version: fixtures::FIXTURE_VERSION,
        model: replay::MODEL.into(),
        tasks_passed: passed.len(),
        tasks_failed: per_task.len() - passed.len(),
        tokens_per_task: if passed.is_empty() { 0.0 } else { round4(passed.iter().map(spent).sum::<usize>() as f64 / passed.len() as f64) },
        tokens_failed: per_task.iter().filter(|t| !t.passed).map(|t| t.input_tokens + t.output_tokens).sum(),
        requests,
        prefix_bytes_per_request: if requests == 0 { 0.0 } else { round4(per_task.iter().map(|t| t.prefix_bytes).sum::<usize>() as f64 / requests as f64) },
        prefix_breaks: per_task.iter().map(|t| t.prefix_breaks).sum(),
        coverage_1024: round4(repo::coverage(&map, &all, 1_024)),
        coverage_4096: round4(repo::coverage(&map, &all, 4_096)),
        mrr_code_words: round4(repo::mrr(&ranks)),
        mrr_described: round4(repo::mrr(&ranks_described)),
        ranks,
        ranks_described,
        per_task,
    })
}

/// Every field where `current` differs from `recorded`, as `name: recorded -> current` lines.
pub fn differences(recorded: &Baseline, current: &Baseline) -> Vec<String> {
    let (a, b) = (serde_json::to_value(recorded).expect("serializes"), serde_json::to_value(current).expect("serializes"));
    let (Some(a), Some(b)) = (a.as_object(), b.as_object()) else { return vec!["baseline is not an object".into()] };
    a.keys()
        .chain(b.keys().filter(|k| !a.contains_key(*k)))
        .filter(|k| a.get(*k) != b.get(*k))
        .map(|k| format!("{k}: {} -> {}", a.get(k).map_or("(missing)".into(), ToString::to_string), b.get(k).map_or("(missing)".into(), ToString::to_string)))
        .collect()
}

/// Checks whether `current` regresses beyond `max_regress` (a non-negative fraction, e.g. `0.0` = no regression)
/// relative to `recorded`. Tokens/breaks must not rise; passed tasks, coverage, and MRR must not fall.
pub fn regressions(recorded: &Baseline, current: &Baseline, max_regress: f64) -> Vec<String> {
    let mut out = Vec::new();
    if current.schema_version != recorded.schema_version {
        out.push(format!("schema_version: {} -> {}", recorded.schema_version, current.schema_version));
    }
    if current.fixture_version != recorded.fixture_version {
        out.push(format!("fixture_version: {} -> {}", recorded.fixture_version, current.fixture_version));
    }
    if current.tasks_passed < recorded.tasks_passed {
        out.push(format!("tasks_passed fell: {} -> {}", recorded.tasks_passed, current.tasks_passed));
    }
    if current.tasks_failed > recorded.tasks_failed {
        out.push(format!("tasks_failed rose: {} -> {}", recorded.tasks_failed, current.tasks_failed));
    }
    let check_max = |out: &mut Vec<String>, name: &str, rec: f64, cur: f64| {
        let limit = rec * (1.0 + max_regress);
        if cur > limit + 1e-9 {
            out.push(format!("{name} rose: {rec} -> {cur} (max allowed {limit})"));
        }
    };
    let check_min = |out: &mut Vec<String>, name: &str, rec: f64, cur: f64| {
        let limit = rec * (1.0 - max_regress);
        if cur + 1e-9 < limit {
            out.push(format!("{name} fell: {rec} -> {cur} (min allowed {limit})"));
        }
    };
    check_max(&mut out, "tokens_per_task", recorded.tokens_per_task, current.tokens_per_task);
    check_max(&mut out, "tokens_failed", recorded.tokens_failed as f64, current.tokens_failed as f64);
    check_max(&mut out, "prefix_breaks", recorded.prefix_breaks as f64, current.prefix_breaks as f64);
    check_max(&mut out, "prefix_bytes_per_request", recorded.prefix_bytes_per_request, current.prefix_bytes_per_request);
    check_min(&mut out, "coverage_1024", recorded.coverage_1024, current.coverage_1024);
    check_min(&mut out, "coverage_4096", recorded.coverage_4096, current.coverage_4096);
    check_min(&mut out, "mrr_code_words", recorded.mrr_code_words, current.mrr_code_words);
    check_min(&mut out, "mrr_described", recorded.mrr_described, current.mrr_described);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bench_is_deterministic() {
        let (a, b) = (measure().unwrap(), measure().unwrap());
        assert_eq!(differences(&a, &b), Vec::<String>::new());
    }

    #[test]
    fn the_bench_measures_something_real() {
        let b = measure().unwrap();
        assert_eq!((b.tasks_passed, b.tasks_failed), (3, 1));
        assert!(b.tokens_per_task > 1_000.0, "{}", b.tokens_per_task);
        assert!(b.tokens_failed > 0);
        assert!(b.requests >= 10 && b.prefix_bytes_per_request > 100.0);
        // The routing task's second prompt pulls `code_map` into the tool list: one break, and only that one.
        assert_eq!(b.prefix_breaks, 1, "{:?}", b.per_task);
        assert!(b.mrr_code_words > 0.5, "{:?}", b.ranks);
        assert!(b.coverage_4096 >= b.coverage_1024 && b.coverage_4096 > 0.5);
        assert!(b.ranks.len() == fixtures::QUESTIONS.len());
    }

    #[test]
    fn a_changed_number_is_reported() {
        let a = measure().unwrap();
        let mut b = a.clone();
        b.prefix_breaks += 1;
        let diff = differences(&a, &b);
        assert_eq!(diff.len(), 1);
        assert!(diff[0].starts_with("prefix_breaks:"), "{diff:?}");
    }

    #[test]
    fn large_outputs_are_compacted_before_they_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        fixtures::write_project(&dir.path().join("p")).unwrap();
        let task = fixtures::TASKS.iter().find(|t| t.name == "migrate-settings-format").unwrap();
        let cost = replay::replay(task, &dir.path().join("p"), &dir.path().join("o"));
        // A 22,000-character build log would be 5,500 tokens raw; compacted to 4,000 characters it is about 1,000.
        assert!(cost.input_tokens < 5_500, "{cost:?}");
        assert_eq!(std::fs::read_dir(dir.path().join("o")).unwrap().count(), 1);
    }

    #[test]
    fn regressions_enforces_token_and_coverage_guardrails() {
        let base = measure().unwrap();
        assert!(regressions(&base, &base, 0.0).is_empty());

        let mut improved = base.clone();
        improved.tokens_per_task -= 100.0;
        improved.coverage_1024 = 1.0;
        assert!(regressions(&base, &improved, 0.0).is_empty());

        let mut worse_tokens = base.clone();
        worse_tokens.tokens_per_task += 1.0;
        let reg = regressions(&base, &worse_tokens, 0.0);
        assert!(reg.iter().any(|r| r.contains("tokens_per_task rose")), "{reg:?}");
        assert!(regressions(&base, &worse_tokens, 0.01).is_empty());

        let mut worse_cov = base.clone();
        worse_cov.coverage_1024 -= 0.05;
        let reg = regressions(&base, &worse_cov, 0.0);
        assert!(reg.iter().any(|r| r.contains("coverage_1024 fell")), "{reg:?}");
    }
}
