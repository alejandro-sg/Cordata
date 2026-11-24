//! The adoption log: who adopted what, from which parent, on what evidence, and the one-command revert.
//!
//! Layout under the learned-state folder: `log.jsonl` (one [`Record`] per line, append-only) and `trees/<sha256>.json`
//! (every parent and child tree, content-addressed and checked against its name when read back).
//!
//! Adopting and reverting are the same transition between two trees. Before it, every path must hold either side's
//! bytes (anything else is someone's edit and is refused); after it, every path must hold the target's. A transition
//! that failed half way can be run again. Only folders the adoption created are removed on revert.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::fsat::Root;
use crate::gate::ReplayPassed;
use crate::{BlastRadius, Surface, Tree};

/// Q9: at most this many automatic adoptions per repo per [`WEEK_SECS`], whatever the policy says.
pub const WEEKLY_CAP: usize = 3;
pub const WEEK_SECS: u64 = 7 * 24 * 60 * 60;

/// Who said yes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Approval {
    /// The person, who saw the diff.
    Person(String),
    /// The gate alone: low blast radius, automatic adoption on, under the weekly cap.
    Automatic,
}

/// Off by default (Q9: none adopt without you at first).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionPolicy {
    pub automatic: bool,
    /// Clamped to [`WEEKLY_CAP`].
    pub weekly_cap: usize,
}

impl Default for AdoptionPolicy {
    fn default() -> Self {
        Self { automatic: false, weekly_cap: WEEKLY_CAP }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Adoption {
    pub id: String,
    pub repo: String,
    pub surface: Surface,
    pub parent: String,
    pub child: String,
    pub evidence: String,
    pub approved_by: String,
    pub automatic: bool,
    pub base_score: f64,
    pub score: f64,
    pub at: u64,
    /// Folders the adoption made, removed again (when empty) on revert.
    #[serde(default)]
    pub created_folders: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Record {
    Adopted(Adoption),
    Reverted { id: String, at: u64 },
}

#[derive(Debug)]
pub enum LearnError {
    /// Automatic adoption is off, the surface is high blast radius, or the weekly cap is reached.
    NeedsPerson(String),
    UnknownId(String),
    AlreadyReverted(String),
    /// A file holds neither side's bytes (an edit, or a later adoption on top): nothing was changed.
    Drifted(String),
    /// A stored tree does not match its fingerprint, or the log does not parse.
    Corrupt(String),
    Io(std::io::Error),
}

impl std::fmt::Display for LearnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NeedsPerson(why) => write!(f, "this needs the person's approval: {why}"),
            Self::UnknownId(id) => write!(f, "no adoption {id}"),
            Self::AlreadyReverted(id) => write!(f, "{id} is already reverted"),
            Self::Drifted(why) => write!(f, "the files are not what the change expects: {why}"),
            Self::Corrupt(why) => write!(f, "learned state is corrupt: {why}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for LearnError {}

impl From<std::io::Error> for LearnError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

pub struct AdoptionLog {
    dir: PathBuf,
}

impl AdoptionLog {
    /// Open (creating) the learned-state folder: [`crate::default_dir`] in a real run.
    pub fn open(dir: impl Into<PathBuf>) -> std::io::Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(dir.join("trees"))?;
        Ok(Self { dir })
    }

    pub fn records(&self) -> Result<Vec<Record>, LearnError> {
        let text = match std::fs::read_to_string(self.dir.join("log.jsonl")) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        text.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).map_err(|e| LearnError::Corrupt(format!("log line: {e}")))).collect()
    }

    /// Adopt: `dest` must hold the parent (the person's own edits are never overwritten), is changed to the child,
    /// and the adoption is logged. Only a [`ReplayPassed`] is accepted, so nothing is adopted without replay.
    pub fn adopt(&self, passed: ReplayPassed, approval: Approval, policy: &AdoptionPolicy, dest: &Path, now: u64) -> Result<Adoption, LearnError> {
        let proposal = passed.validated().proposal();
        let records = self.records()?;
        let approved_by = match &approval {
            Approval::Person(who) if !who.trim().is_empty() => who.trim().to_owned(),
            Approval::Person(_) => return Err(LearnError::NeedsPerson("an approval names who gave it".into())),
            Approval::Automatic => {
                if !policy.automatic {
                    return Err(LearnError::NeedsPerson("automatic adoption is off".into()));
                }
                if proposal.surface.blast_radius() != BlastRadius::Low {
                    return Err(LearnError::NeedsPerson(format!("{:?} is high blast radius", proposal.surface)));
                }
                let cap = policy.weekly_cap.min(WEEKLY_CAP);
                let since = now.saturating_sub(WEEK_SECS);
                let recent = records.iter().filter(|r| matches!(r, Record::Adopted(a) if a.automatic && a.repo == proposal.repo && a.at > since)).count();
                if recent >= cap {
                    return Err(LearnError::NeedsPerson(format!("{recent} automatic adoptions in {} this week; the cap is {cap}", proposal.repo)));
                }
                "automatic".to_owned()
            }
        };
        let root = Root::open(dest)?;
        if !holds(&root, &proposal.parent, &proposal.child)? {
            return Err(LearnError::Drifted(format!("{} does not hold the parent the proposal was made from", dest.display())));
        }
        self.store(&proposal.parent)?;
        self.store(&proposal.child)?;
        let created_folders = transition(&root, &proposal.parent, &proposal.child)?;
        let (parent, child) = (proposal.parent.fingerprint(), proposal.child.fingerprint());
        let n = records.iter().filter(|r| matches!(r, Record::Adopted(_))).count() + 1;
        let adoption = Adoption {
            id: format!("{n:04}-{}", &child[..8]),
            repo: proposal.repo.clone(),
            surface: proposal.surface,
            parent,
            child,
            evidence: proposal.evidence.clone(),
            approved_by,
            automatic: approval == Approval::Automatic,
            base_score: passed.base_score(),
            score: passed.score(),
            at: now,
            created_folders,
        };
        if let Err(e) = self.append(&Record::Adopted(adoption.clone())) {
            // Not logged means not adopted: put the parent back.
            transition(&root, &proposal.child, &proposal.parent)?;
            return Err(e);
        }
        Ok(adoption)
    }

    /// Restore `dest` to the adoption's parent tree, byte for byte: files the child added are removed, files it changed
    /// or removed are written back, folders it made are removed when empty. Refused when a file holds neither side.
    pub fn revert(&self, id: &str, dest: &Path, now: u64) -> Result<(), LearnError> {
        let records = self.records()?;
        let adoption = records
            .iter()
            .find_map(|r| match r {
                Record::Adopted(a) if a.id == id => Some(a),
                _ => None,
            })
            .ok_or_else(|| LearnError::UnknownId(id.to_owned()))?;
        if records.iter().any(|r| matches!(r, Record::Reverted { id: done, .. } if done == id)) {
            return Err(LearnError::AlreadyReverted(id.to_owned()));
        }
        let (parent, child) = (self.load(&adoption.parent)?, self.load(&adoption.child)?);
        let root = Root::open(dest)?;
        transition(&root, &child, &parent)?;
        let mut folders = adoption.created_folders.clone();
        folders.sort_by_key(|f| std::cmp::Reverse(f.len()));
        for folder in folders.iter().filter(|f| crate::spec::safe_relative(f)) {
            root.remove_empty_folder(folder)?;
        }
        self.append(&Record::Reverted { id: id.to_owned(), at: now })
    }

    fn store(&self, tree: &Tree) -> Result<(), LearnError> {
        let path = self.dir.join("trees").join(format!("{}.json", tree.fingerprint()));
        if !path.exists() {
            std::fs::write(&path, serde_json::to_vec(tree).map_err(|e| LearnError::Corrupt(e.to_string()))?)?;
        }
        Ok(())
    }

    fn load(&self, fingerprint: &str) -> Result<Tree, LearnError> {
        if fingerprint.len() != 64 || !fingerprint.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(LearnError::Corrupt(format!("bad fingerprint {fingerprint:?}")));
        }
        let bytes = std::fs::read(self.dir.join("trees").join(format!("{fingerprint}.json")))?;
        let tree: Tree = serde_json::from_slice(&bytes).map_err(|e| LearnError::Corrupt(e.to_string()))?;
        if tree.fingerprint() != fingerprint || !tree.0.keys().all(|p| crate::spec::safe_relative(p)) {
            return Err(LearnError::Corrupt(format!("tree {fingerprint} does not match its contents")));
        }
        Ok(tree)
    }

    fn append(&self, record: &Record) -> Result<(), LearnError> {
        let mut line = serde_json::to_string(record).map_err(|e| LearnError::Corrupt(e.to_string()))?;
        line.push('\n');
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(self.dir.join("log.jsonl"))?;
        file.write_all(line.as_bytes())?;
        file.sync_all()?;
        Ok(())
    }
}

fn paths<'t>(a: &'t Tree, b: &'t Tree) -> BTreeSet<&'t String> {
    a.0.keys().chain(b.0.keys()).collect()
}

/// Does `root` hold exactly `want` at every path either tree names?
fn holds(root: &Root, want: &Tree, other: &Tree) -> Result<bool, LearnError> {
    for path in paths(want, other) {
        if root.read(path)?.as_ref() != want.0.get(path) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Change `root` from `from` to `to`. Each path must hold one side's bytes first (so a half-done run can be resumed);
/// each must hold `to`'s after. Returns the folders it made.
fn transition(root: &Root, from: &Tree, to: &Tree) -> Result<Vec<String>, LearnError> {
    let mut pending = Vec::new();
    for path in paths(from, to) {
        let now = root.read(path)?;
        if now.as_ref() == to.0.get(path) {
            continue;
        }
        if now.as_ref() != from.0.get(path) {
            return Err(LearnError::Drifted(format!("{path} was changed by someone else")));
        }
        pending.push(path);
    }
    let mut created = Vec::new();
    for path in pending {
        match to.0.get(path) {
            Some(bytes) => root.write(path, bytes, &mut created)?,
            None => root.remove(path)?,
        }
    }
    if !holds(root, to, from)? {
        return Err(LearnError::Drifted("the files did not come out as expected".into()));
    }
    Ok(created)
}
