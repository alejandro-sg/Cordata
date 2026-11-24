//! Summary-only fan-in (T9): many reviewers' findings reach the supervisor as counts and a pointer to the full
//! reports, deduplicated by `(scope, issue_key)` with the worst severity kept. The host stores the full text (its
//! offload store) and passes the pointer in.

use std::collections::BTreeMap;

use crate::{Finding, Severity};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FanIn {
    /// What enters the supervisor's context.
    pub summary: String,
    /// Every distinct finding, worst first, for the offloaded report.
    pub findings: Vec<Finding>,
}

/// Merges reports (reviewer name, its findings, or `None` when it did not run). `full_report` is where the host put
/// the complete text. A reviewer that did not run is counted as such, never as zero findings.
pub fn fan_in(reports: &[(&str, Option<Vec<Finding>>)], full_report: &str) -> FanIn {
    let mut merged: BTreeMap<(String, String), Finding> = BTreeMap::new();
    for (_, findings) in reports {
        for f in findings.iter().flatten() {
            let key = (f.scope.clone(), f.issue_key.clone());
            match merged.get(&key) {
                Some(kept) if kept.severity <= f.severity => {}
                _ => {
                    merged.insert(key, f.clone());
                }
            }
        }
    }
    let mut findings: Vec<Finding> = merged.into_values().collect();
    findings.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then(a.scope.cmp(&b.scope))
            .then(a.issue_key.cmp(&b.issue_key))
    });
    let count = |s: Severity| findings.iter().filter(|f| f.severity == s).count();
    let summary = format!(
        "{} reviewer(s), {} not run: {} blocker, {} major, {} minor, {} nit ({} distinct); full report: {full_report}",
        reports.len(),
        reports.iter().filter(|(_, f)| f.is_none()).count(),
        count(Severity::Blocker),
        count(Severity::Major),
        count(Severity::Minor),
        count(Severity::Nit),
        findings.len()
    );
    FanIn { summary, findings }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(sev: Severity, scope: &str, key: &str, text: &str) -> Finding {
        Finding {
            severity: sev,
            scope: scope.into(),
            issue_key: key.into(),
            text: text.into(),
        }
    }

    #[test]
    fn duplicates_merge_to_the_worst_and_the_summary_carries_no_report_text() {
        let long = "x".repeat(10_000);
        let out = fan_in(
            &[
                (
                    "r1",
                    Some(vec![f(Severity::Minor, "src/a.rs", "unwrap", &long)]),
                ),
                (
                    "r2",
                    Some(vec![
                        f(Severity::Major, "src/a.rs", "unwrap", "worse"),
                        f(Severity::Nit, "b", "n", "nit"),
                    ]),
                ),
                ("r3", None),
            ],
            "offload:abc123",
        );
        assert_eq!(out.findings.len(), 2);
        assert_eq!(
            (out.findings[0].severity, out.findings[0].text.as_str()),
            (Severity::Major, "worse")
        );
        assert_eq!(
            out.summary,
            "3 reviewer(s), 1 not run: 0 blocker, 1 major, 0 minor, 1 nit (2 distinct); full report: offload:abc123"
        );
        assert!(out.summary.len() < 200);
    }
}
