//! Checkpoint store trait seam for the L2 orchestrator kernel.
//!
//! Concrete shadow-git (`GitCheckpoints` / `harness-checkpoints`) and copy-based test doubles
//! live above L2.

use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub ok: bool,
    pub id: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RestoreReport {
    pub ok: bool,
    pub reason: String,
    pub files: Vec<String>,
}

pub trait Checkpoints: Send + Sync {
    /// Snapshot `project`. `turn` is the step id, `call` a label like `step 2`.
    fn take(&self, project: &Path, session_id: &str, turn: &str, call: &str) -> Snapshot;

    /// Put the project (or only `paths`, as project-relative pathspecs) back as it was at `id`.
    fn restore(&self, project: &Path, id: &str, paths: Option<&[String]>, session_id: &str) -> RestoreReport;

    /// `(patch, stat)` of what changed since `id`, limited to `paths` when given.
    fn diff_since(&self, project: &Path, id: &str, paths: Option<&[String]>) -> (String, String);

    /// The project-relative paths that differ now from checkpoint `id`; `None` when it cannot tell (never an empty
    /// list in that case). Stores that cannot answer keep the default.
    fn changes_since(&self, _project: &Path, _id: &str) -> Option<Vec<String>> {
        None
    }
}
