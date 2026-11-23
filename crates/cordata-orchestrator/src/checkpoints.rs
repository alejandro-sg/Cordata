//! The seam to the checkpoint store: snapshot the project before a step, restore it when
//! the step must be undone, diff against it to carry partial work in a handoff.
//!
//! [`Checkpoints`], [`Snapshot`], and [`RestoreReport`] live in `harness-orchestra` (L2);
//! [`GitCheckpoints`] is the production shadow-git store until `harness-checkpoints` (M6d).

use std::path::Path;

pub use harness_orchestra::checkpoints::{Checkpoints, RestoreReport, Snapshot};

/// The shadow-git store behind the executor's [`Checkpoints`] contract.
pub struct GitCheckpoints {
    store: cordata_checkpoints::Store,
}

impl GitCheckpoints {
    pub fn new(store: cordata_checkpoints::Store) -> Self {
        Self { store }
    }

    /// `$CORDATA_HOME` or `~/.cordata`.
    pub fn from_env() -> Self {
        Self::new(cordata_checkpoints::Store::from_env())
    }
}

impl Checkpoints for GitCheckpoints {
    fn take(&self, project: &Path, session_id: &str, turn: &str, call: &str) -> Snapshot {
        let snap = self.store.take(
            project,
            &cordata_checkpoints::TakeOptions {
                kind: "pre".into(),
                tool: "orchestrator".into(),
                agent: "executor".into(),
                session_id: session_id.into(),
                turn: turn.into(),
                call: call.into(),
                ..Default::default()
            },
        );
        Snapshot {
            ok: snap.ok,
            id: snap.id,
            reason: snap.reason.unwrap_or_default(),
        }
    }

    fn restore(&self, project: &Path, id: &str, paths: Option<&[String]>, session_id: &str) -> RestoreReport {
        let report = self.store.restore(
            project,
            id,
            &cordata_checkpoints::RestoreOptions {
                paths: paths.map(<[String]>::to_vec),
                session_id: session_id.into(),
                ..Default::default()
            },
        );
        RestoreReport {
            ok: report.ok,
            reason: report.reason.unwrap_or_default(),
            files: report.files.into_iter().map(|f| f.path).collect(),
        }
    }

    fn diff_since(&self, project: &Path, id: &str, paths: Option<&[String]>) -> (String, String) {
        self.store.diff_since(project, id, paths)
    }

    fn changes_since(&self, project: &Path, id: &str) -> Option<Vec<String>> {
        Some(self.store.changes_since(project, id, None)?.into_iter().map(|c| c.path).collect())
    }
}
