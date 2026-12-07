//! The seam to the checkpoint store: snapshot the project before a step, restore it when
//! the step must be undone, diff against it to carry partial work in a handoff.
//!
//! [`Checkpoints`], [`Snapshot`], and [`RestoreReport`] live in `harness-orchestra` (L2);
//! [`GitCheckpoints`] is the production shadow-git store until `harness-checkpoints` (M6d).

use std::path::Path;

pub use harness_orchestra::checkpoints::{Checkpoints, RestoreReport, Snapshot};

/// The shadow-git store behind the executor's [`Checkpoints`] contract.
pub struct GitCheckpoints {
    store: harness_checkpoints::Store,
}

impl GitCheckpoints {
    pub fn new(store: harness_checkpoints::Store) -> Self {
        Self { store }
    }

    /// `$CORDATA_HOME` or `~/.cordata`.
    pub fn from_env() -> Self {
        Self::new(harness_checkpoints::Store::from_harness_env(&harness_security::HarnessEnv::from_process()))
    }
}

impl Checkpoints for GitCheckpoints {
    fn take(&self, project: &Path, session_id: &str, turn: &str, call: &str) -> Snapshot {
        let snap = self.store.take(
            project,
            &harness_checkpoints::TakeOptions {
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
            &harness_checkpoints::RestoreOptions {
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

    /// The store is a path and a home: a copy is the same store, so its git work can run off the run's thread.
    fn detached(&self) -> Option<std::sync::Arc<dyn Checkpoints>> {
        Some(std::sync::Arc::new(Self { store: self.store.clone() }))
    }
}
