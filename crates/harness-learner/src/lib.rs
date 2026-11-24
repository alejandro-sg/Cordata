//! `harness-learner` (L1): what a learner sees of the learning gate (harness RFC M10). It proposes a change to one
//! [`Surface`] as a parent and a child [`Tree`], and on a retry hears the validator's problems verbatim.
//!
//! The gate itself (validator, replay, adoption log) is `harness-learn`, which only L4 hosts may depend on
//! (`scripts/check-layers.sh`). A learner lives below L4, so it cannot import the grader.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// What a learned change touches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Surface {
    MicroSkill,
    PruningCount,
    Prompt,
    Policy,
    Routing,
    HarnessFile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlastRadius {
    Low,
    High,
}

impl Surface {
    /// Micro-skills and pruning counts are low; prompts, policy, routing and harness files always need the person.
    pub fn blast_radius(self) -> BlastRadius {
        match self {
            Self::MicroSkill | Self::PruningCount => BlastRadius::Low,
            Self::Prompt | Self::Policy | Self::Routing | Self::HarnessFile => BlastRadius::High,
        }
    }
}

/// A learned artifact's files: relative path to bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tree(pub BTreeMap<String, Vec<u8>>);

impl Tree {
    pub fn from_files<P: Into<String>, B: Into<Vec<u8>>>(files: impl IntoIterator<Item = (P, B)>) -> Self {
        Self(files.into_iter().map(|(p, b)| (p.into(), b.into())).collect())
    }

    /// SHA-256 over every path and its bytes, length-prefixed so no two trees share one.
    pub fn fingerprint(&self) -> String {
        let mut hash = Sha256::new();
        for (path, bytes) in &self.0 {
            hash.update((path.len() as u64).to_le_bytes());
            hash.update(path.as_bytes());
            hash.update((bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        }
        hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// One proposed change. `repo` is checked against the host's own identity for the repo, never trusted as given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    pub repo: String,
    pub surface: Surface,
    /// What the files are now, as the learner read them; adoption checks it against the files.
    pub parent: Tree,
    pub child: Tree,
    /// Why: the receipts, tapes or outcomes it came from.
    pub evidence: String,
}

/// Proposes one change. `problems` is `None` on the first try and the validator's words on the retry.
pub trait Learner {
    fn propose(&mut self, problems: Option<&[String]>) -> Option<Proposal>;
}
