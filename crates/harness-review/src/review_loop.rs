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
    /// The reviewer failed this many times (crashed, timed out, answered prose). Twice or more is "not run".
    Failed { attempts: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    Cap,
    Churn { scope: String, issue_key: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopState {
    /// Fix what is open and review again; `open` are the unsettled findings, worst first.
    Continue { round: u32, open: Vec<Finding> },
    Converged { rounds: u32 },
    /// One question to the person.
    AskPerson(Ask),
}

pub const CAP: u32 = 5;
pub const CLEAN_ROUNDS: u32 = 2;

#[derive(Debug, Default, Clone)]
pub struct ReviewLoop {
    round: u32,
    clean_streak: u32,
    /// Every finding seen, by `(scope, issue_key)`, and whether it is settled.
    seen: BTreeMap<(String, String), (Finding, bool)>,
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

    /// The person or the drafter settled a finding (fixed, or accepted as is).
    pub fn settle(&mut self, scope: &str, issue_key: &str) {
        if let Some(entry) = self.seen.get_mut(&(scope.to_owned(), issue_key.to_owned())) {
            entry.1 = true;
        }
    }

    /// Records one round and says what happens next.
    pub fn record(&mut self, results: &[ReviewerResult]) -> LoopState {
        self.round += 1;
        let mut not_run = results.is_empty();
        for result in results {
            match result {
                ReviewerResult::Failed { attempts } if *attempts >= 2 => not_run = true,
                ReviewerResult::Failed { .. } => not_run = true,
                ReviewerResult::Ran(findings) => {
                    for f in findings {
                        let key = (f.scope.clone(), f.issue_key.clone());
                        let new = !self.seen.contains_key(&key);
                        if new && self.fixed_scopes.iter().any(|s| overlaps(s, &f.scope)) {
                            return LoopState::AskPerson(Ask::Churn { scope: f.scope.clone(), issue_key: f.issue_key.clone() });
                        }
                        // Reported again: open again, whatever was said before.
                        self.seen.insert(key, (f.clone(), false));
                    }
                }
            }
        }
        let mut open: Vec<Finding> = self.seen.values().filter(|(f, settled)| !settled && f.severity <= Severity::Major).map(|(f, _)| f.clone()).collect();
        open.sort_by(|a, b| a.severity.cmp(&b.severity).then(a.scope.cmp(&b.scope)));
        let clean = open.is_empty() && !not_run;
        self.clean_streak = if clean { self.clean_streak + 1 } else { 0 };
        if self.clean_streak >= CLEAN_ROUNDS {
            return LoopState::Converged { rounds: self.round };
        }
        if self.round >= CAP {
            return LoopState::AskPerson(Ask::Cap);
        }
        LoopState::Continue { round: self.round, open }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(sev: Severity, scope: &str, key: &str) -> Finding {
        Finding { severity: sev, scope: scope.into(), issue_key: key.into(), text: key.into() }
    }

    #[test]
    fn two_clean_rounds_converge_and_a_failed_reviewer_is_never_clean() {
        let mut l = ReviewLoop::new();
        let first = l.record(&[ReviewerResult::Ran(vec![f(Severity::Major, "src/a.rs", "unwrap"), f(Severity::Nit, "src/b.rs", "name")])]);
        assert!(matches!(&first, LoopState::Continue { open, .. } if open.len() == 1), "{first:?}");
        l.settle("src/a.rs", "unwrap");
        assert!(matches!(l.record(&[ReviewerResult::Failed { attempts: 2 }]), LoopState::Continue { .. }), "not run is not clean");
        assert!(matches!(l.record(&[ReviewerResult::Ran(vec![])]), LoopState::Continue { .. }));
        assert_eq!(l.record(&[ReviewerResult::Ran(vec![f(Severity::Minor, "src/c.rs", "doc")])]), LoopState::Converged { rounds: 4 });
    }

    #[test]
    fn cap_and_churn_ask_the_person() {
        let mut l = ReviewLoop::new();
        for _ in 0..4 {
            assert!(matches!(l.record(&[ReviewerResult::Ran(vec![f(Severity::Blocker, "x", "y")])]), LoopState::Continue { .. }));
        }
        assert_eq!(l.record(&[ReviewerResult::Ran(vec![f(Severity::Blocker, "x", "y")])]), LoopState::AskPerson(Ask::Cap));
        let mut churn = ReviewLoop::new();
        churn.record(&[ReviewerResult::Ran(vec![f(Severity::Major, "src/a.rs", "unwrap")])]);
        churn.applied_fix("src/");
        assert_eq!(
            churn.record(&[ReviewerResult::Ran(vec![f(Severity::Minor, "src/b.rs", "new-issue")])]),
            LoopState::AskPerson(Ask::Churn { scope: "src/b.rs".into(), issue_key: "new-issue".into() })
        );
    }
}
