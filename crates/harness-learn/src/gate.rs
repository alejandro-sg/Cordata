//! The replay gate: the base and the child are scored on the host's fixed replay set, the base is always in the pool
//! and wins ties, and abstaining is the default. A [`ReplayPassed`] can only come from [`replay`] and owns the
//! validated proposal it is for, so adopting without replay, or with another proposal's replay, does not compile.
//!
//! ```compile_fail
//! let forged = harness_learn::gate::ReplayPassed { base_score: 0.0, score: 1.0 };
//! ```

use crate::Tree;
use crate::spec::Validated;

/// Scores a tree on a fixed synthetic replay set. `None` abstains. Implemented by the host, never by a learner.
pub trait Grader {
    fn grade(&self, tree: &Tree) -> Option<f64>;
}

/// Proof that this validated proposal's child beat its base on replay. Not `Clone`: one replay, one adoption.
#[derive(Debug, PartialEq)]
pub struct ReplayPassed {
    validated: Validated,
    base_score: f64,
    score: f64,
}

impl ReplayPassed {
    pub fn validated(&self) -> &Validated {
        &self.validated
    }
    pub fn base_score(&self) -> f64 {
        self.base_score
    }
    pub fn score(&self) -> f64 {
        self.score
    }
}

#[derive(Debug, PartialEq)]
pub enum Replay {
    Improves(ReplayPassed),
    /// The base stays; why.
    KeptBase(String),
}

/// The child must score strictly above the base; a tie, a regression, an abstention or a non-finite score keeps it.
pub fn replay(validated: Validated, grader: &dyn Grader) -> Replay {
    let finite = |s: Option<f64>| s.filter(|v| v.is_finite());
    let proposal = validated.proposal();
    let Some(base_score) = finite(grader.grade(&proposal.parent)) else { return Replay::KeptBase("the grader abstained on the base".into()) };
    let Some(score) = finite(grader.grade(&proposal.child)) else { return Replay::KeptBase("the grader abstained on the child".into()) };
    if score <= base_score {
        return Replay::KeptBase(format!("the child scored {score} against the base's {base_score}: no change wins ties"));
    }
    Replay::Improves(ReplayPassed { validated, base_score, score })
}
