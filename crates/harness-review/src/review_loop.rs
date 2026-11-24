//! The review loop as a state machine (06-self-healing, "Fresh-context review loop").
//!
//! A round is **clean** when no Blocker or Major finding is unsettled and no reviewer is "not run" (a reviewer that
//! failed twice is "not run", never "zero findings"). Two clean rounds **converge**. Five rounds is the **cap**. A new
//! finding whose scope overlaps a fix already applied is **churn**. Cap and churn ask the person one question.

use std::collections::{BTreeMap, BTreeSet};

use crate::{Finding, Severity};

/// One reviewer's part of a round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewerResult {
    Ran(Vec<Finding>),
    /// The reviewer did not produce a review (crashed, timed out, answered prose) after `attempts` tries. The host
    /// retries once; what reaches the loop is final, so any failure here is "not run" and the round is not clean.
    Failed {
        attempts: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    Cap,
    Churn { scope: String, issue_key: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopState {
    /// Fix what is open and review again; `open` are the unsettled findings, worst first.
    Continue {
        round: u32,
        open: Vec<Finding>,
    },
    Converged {
        rounds: u32,
    },
    /// One question to the person.
    AskPerson(Ask),
}

pub const CAP: u32 = 5;
pub const CLEAN_ROUNDS: u32 = 2;

#[derive(Debug, Default, Clone)]
pub struct ReviewLoop {
    round: u32,
    clean_streak: u32,
    /// Every finding seen, by `(scope, issue_key)`, with the worst severity reported for it.
    seen: BTreeMap<(String, String), Finding>,
    /// Settled findings and the severity they were settled at: reported again no worse, they stay settled.
    settled: BTreeMap<(String, String), Severity>,
    fixed_scopes: BTreeSet<String>,
}

fn overlaps(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim_end_matches('/'), b.trim_end_matches('/'));
    a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
}

impl ReviewLoop {
    pub fn new() -> Self {
        Self::default()
    }

    /// A fix was applied to `scope` (a file or folder); a later new finding there is churn.
    pub fn applied_fix(&mut self, scope: &str) {
        self.fixed_scopes.insert(scope.to_owned());
    }

    /// The person or the drafter settled a finding (fixed, or accepted as is). It stays settled when reported again,
    /// unless a reviewer reports it as worse.
    pub fn settle(&mut self, scope: &str, issue_key: &str) {
        let key = (scope.to_owned(), issue_key.to_owned());
        if let Some(f) = self.seen.get(&key) {
            self.settled.insert(key, f.severity);
        }
    }

    /// Records one round and says what happens next. Every finding of the round is recorded before deciding.
    pub fn record(&mut self, results: &[ReviewerResult]) -> LoopState {
        self.round += 1;
        let mut not_run = results.is_empty();
        let mut churn: Option<Ask> = None;
        // The round's findings, the worst severity per issue when reviewers disagree.
        let mut round: BTreeMap<(String, String), Finding> = BTreeMap::new();
        for result in results {
            match result {
                ReviewerResult::Failed { .. } => not_run = true,
                ReviewerResult::Ran(findings) => {
                    for f in findings {
                        let key = (f.scope.clone(), f.issue_key.clone());
                        match round.get(&key) {
                            Some(kept) if kept.severity <= f.severity => {}
                            _ => {
                                round.insert(key, f.clone());
                            }
                        }
                    }
                }
            }
        }
        for (key, f) in round {
            let new = !self.seen.contains_key(&key);
            if new && churn.is_none() && self.fixed_scopes.iter().any(|s| overlaps(s, &f.scope)) {
                churn = Some(Ask::Churn {
                    scope: f.scope.clone(),
                    issue_key: f.issue_key.clone(),
                });
            }
            if self.settled.get(&key).is_some_and(|&at| f.severity < at) {
                self.settled.remove(&key); // reported as worse: open again
            }
            let worst = self
                .seen
                .get(&key)
                .map_or(f.severity, |seen| seen.severity.min(f.severity));
            self.seen.insert(
                key,
                Finding {
                    severity: worst,
                    ..f
                },
            );
        }
        let mut open: Vec<Finding> = self
            .seen
            .iter()
            .filter(|(k, f)| !self.settled.contains_key(*k) && f.severity <= Severity::Major)
            .map(|(_, f)| f.clone())
            .collect();
        open.sort_by(|a, b| a.severity.cmp(&b.severity).then(a.scope.cmp(&b.scope)));
        let clean = open.is_empty() && !not_run && churn.is_none();
        self.clean_streak = if clean { self.clean_streak + 1 } else { 0 };
        if let Some(ask) = churn {
            return LoopState::AskPerson(ask);
        }
        if self.clean_streak >= CLEAN_ROUNDS {
            return LoopState::Converged { rounds: self.round };
        }
        if self.round >= CAP {
            return LoopState::AskPerson(Ask::Cap);
        }
        LoopState::Continue {
            round: self.round,
            open,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(sev: Severity, scope: &str, key: &str) -> Finding {
        Finding {
            severity: sev,
            scope: scope.into(),
            issue_key: key.into(),
            text: key.into(),
        }
    }

    #[test]
    fn two_clean_rounds_converge_and_a_failed_reviewer_is_never_clean() {
        let mut l = ReviewLoop::new();
        let first = l.record(&[ReviewerResult::Ran(vec![
            f(Severity::Major, "src/a.rs", "unwrap"),
            f(Severity::Nit, "src/b.rs", "name"),
        ])]);
        assert!(
            matches!(&first, LoopState::Continue { open, .. } if open.len() == 1),
            "{first:?}"
        );
        l.settle("src/a.rs", "unwrap");
        assert!(
            matches!(
                l.record(&[ReviewerResult::Failed { attempts: 2 }]),
                LoopState::Continue { .. }
            ),
            "not run is not clean"
        );
        assert!(matches!(
            l.record(&[ReviewerResult::Ran(vec![])]),
            LoopState::Continue { .. }
        ));
        assert_eq!(
            l.record(&[ReviewerResult::Ran(vec![f(
                Severity::Minor,
                "src/c.rs",
                "doc"
            )])]),
            LoopState::Converged { rounds: 4 }
        );
    }

    #[test]
    fn cap_and_churn_ask_the_person() {
        let mut l = ReviewLoop::new();
        for _ in 0..4 {
            assert!(matches!(
                l.record(&[ReviewerResult::Ran(vec![f(Severity::Blocker, "x", "y")])]),
                LoopState::Continue { .. }
            ));
        }
        assert_eq!(
            l.record(&[ReviewerResult::Ran(vec![f(Severity::Blocker, "x", "y")])]),
            LoopState::AskPerson(Ask::Cap)
        );
        let mut churn = ReviewLoop::new();
        churn.record(&[ReviewerResult::Ran(vec![f(
            Severity::Major,
            "src/a.rs",
            "unwrap",
        )])]);
        churn.applied_fix("src/");
        assert_eq!(
            churn.record(&[ReviewerResult::Ran(vec![f(
                Severity::Minor,
                "src/b.rs",
                "new-issue"
            )])]),
            LoopState::AskPerson(Ask::Churn {
                scope: "src/b.rs".into(),
                issue_key: "new-issue".into()
            })
        );
    }
}

#[cfg(test)]
mod review_fixes {
    use super::*;

    fn f(sev: Severity, scope: &str, key: &str) -> Finding {
        Finding {
            severity: sev,
            scope: scope.into(),
            issue_key: key.into(),
            text: key.into(),
        }
    }

    /// Two reviewers disagreeing on one issue: the worse severity counts.
    #[test]
    fn the_worse_report_of_one_issue_wins() {
        let mut l = ReviewLoop::new();
        let st = l.record(&[
            ReviewerResult::Ran(vec![f(Severity::Blocker, "a", "k")]),
            ReviewerResult::Ran(vec![f(Severity::Nit, "a", "k")]),
        ]);
        assert!(
            matches!(&st, LoopState::Continue { open, .. } if open.len() == 1 && open[0].severity == Severity::Blocker),
            "{st:?}"
        );
    }

    /// Churn records the finding, breaks the clean streak, and a later clean round cannot forget the blocker.
    #[test]
    fn churn_keeps_its_finding_and_breaks_the_streak() {
        let mut l = ReviewLoop::new();
        assert!(matches!(
            l.record(&[ReviewerResult::Ran(vec![])]),
            LoopState::Continue { .. }
        ));
        l.applied_fix("src");
        let churn = l.record(&[ReviewerResult::Ran(vec![
            f(Severity::Blocker, "src/b.rs", "new"),
            f(Severity::Major, "docs/x.md", "other"),
        ])]);
        assert!(matches!(churn, LoopState::AskPerson(Ask::Churn { .. })));
        let after = l.record(&[ReviewerResult::Ran(vec![])]);
        assert!(
            matches!(&after, LoopState::Continue { open, .. } if open.len() == 2),
            "the churning blocker and the later finding stay open: {after:?}"
        );
    }

    /// A finding accepted as is stays settled when reported again at the same severity, and reopens when worse.
    #[test]
    fn a_settled_finding_stays_settled_unless_it_gets_worse() {
        let mut l = ReviewLoop::new();
        l.record(&[ReviewerResult::Ran(vec![f(Severity::Major, "a", "k")])]);
        l.settle("a", "k");
        assert!(
            matches!(l.record(&[ReviewerResult::Ran(vec![f(Severity::Major, "a", "k")])]), LoopState::Continue { open, .. } if open.is_empty())
        );
        assert!(
            matches!(l.record(&[ReviewerResult::Ran(vec![f(Severity::Blocker, "a", "k")])]), LoopState::Continue { open, .. } if open.len() == 1)
        );
    }
}
