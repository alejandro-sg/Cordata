//! Checkpoint store trait seam for the L2 orchestrator kernel.
//!
//! Concrete shadow-git (`GitCheckpoints` / `harness-checkpoints`) and copy-based test doubles
//! live above L2.

use std::path::Path;
use std::sync::Arc;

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

    /// An owned handle to the same store, so its blocking git work can run off the run's async thread (H6). `None`
    /// (the default): the executor calls the store in place.
    fn detached(&self) -> Option<Arc<dyn Checkpoints>> {
        None
    }
}

/// Snapshot, restore and diff on the runtime's blocking pool when the store can be detached, in place otherwise.
pub(crate) async fn take_off_thread(store: &dyn Checkpoints, project: &Path, session_id: &str, turn: &str, call: &str) -> Snapshot {
    let Some(owned) = store.detached() else { return store.take(project, session_id, turn, call) };
    let (project, session_id, turn, call) = (project.to_path_buf(), session_id.to_owned(), turn.to_owned(), call.to_owned());
    crate::blocking::run(move || owned.take(&project, &session_id, &turn, &call)).await
}

pub(crate) async fn restore_off_thread(store: &dyn Checkpoints, project: &Path, id: &str, paths: Option<&[String]>, session_id: &str) -> RestoreReport {
    let Some(owned) = store.detached() else { return store.restore(project, id, paths, session_id) };
    let (project, id, paths, session_id) = (project.to_path_buf(), id.to_owned(), paths.map(<[String]>::to_vec), session_id.to_owned());
    crate::blocking::run(move || owned.restore(&project, &id, paths.as_deref(), &session_id)).await
}

pub(crate) async fn diff_off_thread(store: &dyn Checkpoints, project: &Path, id: &str, paths: Option<&[String]>) -> (String, String) {
    let Some(owned) = store.detached() else { return store.diff_since(project, id, paths) };
    let (project, id, paths) = (project.to_path_buf(), id.to_owned(), paths.map(<[String]>::to_vec));
    crate::blocking::run(move || owned.diff_since(&project, &id, paths.as_deref())).await
}
