//! Proposing: ask the learner, validate, and on problems ask once more with them verbatim.

use crate::Learner;
use crate::spec::{SurfaceSpec, Validated};

/// What proposing came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proposed {
    Validated(Validated),
    /// Nothing changes; why, recorded.
    KeptBase { problems: Vec<String> },
}

/// Propose, validate, and on problems retry once with them verbatim; a second failure keeps the base.
pub fn propose(learner: &mut dyn Learner, spec: &SurfaceSpec) -> Proposed {
    let mut problems: Option<Vec<String>> = None;
    for _ in 0..2 {
        let Some(proposal) = learner.propose(problems.as_deref()) else {
            return Proposed::KeptBase { problems: vec!["the learner proposed nothing".into()] };
        };
        match spec.validate(proposal) {
            Ok(validated) => return Proposed::Validated(validated),
            Err(rejected) => problems = Some(rejected.problems),
        }
    }
    Proposed::KeptBase { problems: problems.unwrap_or_default() }
}
