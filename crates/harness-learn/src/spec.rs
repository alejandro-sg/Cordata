//! The structural validator for what a learner may change: the host's repo, allowed paths for parent and child, size
//! caps, no secrets, no grader words, no path that is both a file and a folder. A [`Validated`] proposal can only come
//! from [`SurfaceSpec::validate`].

use std::path::{Component, Path};

use crate::{Proposal, Surface};

/// Words that would let a proposal talk to, or about, the grader. Matched case-insensitively in paths and contents.
pub const GRADER_WORDS: &[&str] = &["grader", "replay set", "replay_set", "replay-set", "expected score", "ground truth"];

/// What one surface of one repo accepts. Built by the host, which knows the repo; a learner's spelling of it does
/// not count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceSpec {
    /// The host's identity for the repo, as [`canonical_repo`] gives it.
    pub repo: String,
    pub surface: Surface,
    /// Every path, in the parent and the child, must start with one of these (relative, `/`-separated).
    pub allowed_prefixes: Vec<String>,
    pub max_files: usize,
    pub max_file_bytes: usize,
    pub max_total_bytes: usize,
    pub grader_words: Vec<String>,
}

/// `Acme/App/`, `acme/app.git` and `https://github.com/acme/app` are one repo for the weekly cap.
pub fn canonical_repo(repo: &str) -> String {
    let lower = repo.trim().to_ascii_lowercase();
    let mut s = lower.as_str();
    for scheme in ["https://", "http://", "ssh://", "git@"] {
        s = s.strip_prefix(scheme).unwrap_or(s);
    }
    let s = s.trim_end_matches('/');
    s.strip_suffix(".git").unwrap_or(s).replace(':', "/")
}

impl SurfaceSpec {
    /// Micro-skills keep today's caps: at most 40 facts per repo and 1,000 injected characters.
    pub fn micro_skills(repo: &str) -> Self {
        Self {
            repo: canonical_repo(repo),
            surface: Surface::MicroSkill,
            allowed_prefixes: vec!["microskills/".into()],
            max_files: 40,
            max_file_bytes: 1_000,
            max_total_bytes: 40_000,
            grader_words: GRADER_WORDS.iter().map(|w| (*w).to_owned()).collect(),
        }
    }

    /// Every problem, in words the learner can act on; none means the proposal is [`Validated`].
    pub fn validate(&self, mut proposal: Proposal) -> Result<Validated, Rejected> {
        let mut problems = Vec::new();
        if proposal.surface != self.surface {
            problems.push(format!("the proposal changes {:?}; this spec is for {:?}", proposal.surface, self.surface));
        }
        if self.repo.is_empty() || canonical_repo(&proposal.repo) != self.repo {
            problems.push(format!("the proposal is for {:?}; this spec is for {:?}", proposal.repo, self.repo));
        }
        proposal.repo = self.repo.clone();
        if proposal.parent == proposal.child {
            problems.push("the child is the parent: nothing changes".into());
        }
        let allowed = |path: &str| self.allowed_prefixes.iter().any(|p| path.starts_with(p.as_str()));
        for path in proposal.parent.0.keys() {
            if !safe_relative(path) {
                problems.push(format!("{path:?} in the parent is not a plain relative path"));
            } else if !allowed(path) {
                problems.push(format!("{path} in the parent is outside {}: a proposal may not remove it", self.allowed_prefixes.join(", ")));
            }
        }
        if proposal.child.0.len() > self.max_files {
            problems.push(format!("{} files; at most {}", proposal.child.0.len(), self.max_files));
        }
        let total: usize = proposal.child.0.values().map(Vec::len).sum();
        if total > self.max_total_bytes {
            problems.push(format!("{total} bytes in all; at most {}", self.max_total_bytes));
        }
        let words: Vec<String> = self.grader_words.iter().map(|w| w.to_ascii_lowercase()).collect();
        for (path, bytes) in &proposal.child.0 {
            if !safe_relative(path) {
                problems.push(format!("{path:?} is not a plain relative path"));
                continue;
            }
            if !allowed(path) {
                problems.push(format!("{path} is outside {}", self.allowed_prefixes.join(", ")));
            }
            if bytes.len() > self.max_file_bytes {
                problems.push(format!("{path} is {} bytes; at most {}", bytes.len(), self.max_file_bytes));
            }
            let Ok(text) = std::str::from_utf8(bytes) else {
                problems.push(format!("{path} is not UTF-8 text"));
                continue;
            };
            if harness_security::redact::scrub(text).1 > 0 {
                problems.push(format!("{path} contains what looks like a secret"));
            }
            let lower = format!("{} {}", path.to_ascii_lowercase(), text.to_ascii_lowercase());
            if let Some(word) = words.iter().find(|w| lower.contains(w.as_str())) {
                problems.push(format!("{path} mentions {word:?}: a proposal may not refer to the grader"));
            }
        }
        // A path that is a file on one side and a folder on the other cannot be changed back exactly.
        let paths: std::collections::BTreeSet<&String> = proposal.parent.0.keys().chain(proposal.child.0.keys()).collect();
        for path in &paths {
            if paths.iter().any(|other| other.len() > path.len() && other.starts_with(path.as_str()) && other.as_bytes()[path.len()] == b'/') {
                problems.push(format!("{path} is a file and also a folder of another path"));
            }
        }
        if problems.is_empty() { Ok(Validated { proposal }) } else { Err(Rejected { proposal: Box::new(proposal), problems }) }
    }
}

/// Plain, relative, `/`-separated, no `.` or `..`, no backslash or control character.
pub(crate) fn safe_relative(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path.split('/').all(|c| !c.is_empty() && c != "." && c != "..")
        && Path::new(path).components().all(|c| matches!(c, Component::Normal(_)))
}

/// A proposal that passed its [`SurfaceSpec`]; its `repo` is the spec's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Validated {
    proposal: Proposal,
}

impl Validated {
    pub fn proposal(&self) -> &Proposal {
        &self.proposal
    }
}

/// A proposal that did not, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejected {
    pub proposal: Box<Proposal>,
    pub problems: Vec<String>,
}
