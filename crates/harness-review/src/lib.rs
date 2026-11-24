//! `harness-review`: fresh-context review (harness RFC M9b, L2; shapes from the elephant-goldfish model).
//!
//! * [`goldfish`]  what a fresh reviewer may see: the diff and a path-contained reading list, never the drafter's
//!   conversation; and when a review may be called "goldfish".
//! * [`review_loop`]  the loop as an enum: clean rounds, converged after two, a cap of five, churn; cap and churn ask
//!   the person once.
//! * [`fanin`]  summary-only fan-in (T9): the supervisor sees counts and a pointer, not every report.
//!
//! Policy: no judge call per turn by default ([`ReviewPolicy::default`]); a review runs at a step's end.

pub mod fanin;
pub mod goldfish;
pub mod review_loop;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Blocker,
    Major,
    Minor,
    Nit,
}

/// One finding, keyed by `(scope, issue_key)`: the same issue reported again in a later round is the same finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub severity: Severity,
    /// A file or folder the finding is about (project-relative).
    pub scope: String,
    /// A short stable name for the issue, chosen by the reviewer.
    pub issue_key: String,
    pub text: String,
}

/// `<reviewer>-<round>-<n>`.
pub fn finding_id(reviewer: &str, round: u32, n: usize) -> String {
    format!("{reviewer}-{round}-{n}")
}

/// When reviews run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewPolicy {
    /// A judge call after every agent turn: costly, so off unless asked for.
    pub per_turn: bool,
    /// A review at the end of every step.
    pub per_step: bool,
}

impl Default for ReviewPolicy {
    fn default() -> Self {
        Self {
            per_turn: false,
            per_step: true,
        }
    }
}

/// A reviewer's answer: `{"findings": [{severity, scope, issue_key, text}]}`. Anything else is not a review.
pub fn parse_findings(answer: &str) -> Option<Vec<Finding>> {
    #[derive(Deserialize)]
    struct Answer {
        findings: Vec<Finding>,
    }
    serde_json::from_str::<Answer>(answer.trim())
        .ok()
        .map(|a| a.findings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_judge_per_turn_by_default_and_answers_parse_strictly() {
        assert!(!ReviewPolicy::default().per_turn && ReviewPolicy::default().per_step);
        let f = parse_findings(r#"{"findings":[{"severity":"major","scope":"src/a.rs","issue_key":"unwrap","text":"may panic"}]}"#).unwrap();
        assert_eq!(
            (f[0].severity, f[0].issue_key.as_str()),
            (Severity::Major, "unwrap")
        );
        assert!(
            parse_findings("looks good to me").is_none(),
            "prose is not zero findings"
        );
        assert_eq!(finding_id("r1", 2, 3), "r1-2-3");
    }
}
