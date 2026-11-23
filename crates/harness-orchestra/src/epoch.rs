//! H-11 epoch fencing: monotonically increasing epochs per run and per step so stale workers and writes from prior
//! epochs are rejected.

use std::collections::BTreeMap;

use harness_store::{RunStore, StoreError};
use serde::{Deserialize, Serialize};

use crate::record::{RunRecord, load_run, save_run};
use crate::types::StepId;
use crate::worker::{TaskPacket, WorkerResult};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EpochError {
    #[error("step '{step_id}' has no active epoch (got {got})")]
    NoActiveEpoch { step_id: String, got: u32 },
    #[error("stale epoch for step '{step_id}': got {got}, expected {expected}")]
    StaleEpoch { step_id: String, got: u32, expected: u32 },
    #[error("invalid future epoch for step '{step_id}': got {got}, current {current}")]
    FutureEpoch { step_id: String, got: u32, current: u32 },
    #[error("stale run epoch: got {got}, expected {expected}")]
    StaleRunEpoch { got: u32, expected: u32 },
}

/// Per-step lease tracking the highest issued epoch and whether that epoch is currently open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StepLease {
    /// Highest epoch ever issued to this step (`0` if never dispatched).
    pub issued: u32,
    /// Currently open epoch, or `None` once retired (completed, crashed, paused, cancelled, or failed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<u32>,
}

/// Monotonically increasing epoch fence across a run and its steps (RFC invariant H-11).
///
/// Every dispatch advances `high_water` strictly by 1, so every worker attempt across every step and across
/// pause/resume restarts receives a unique, strictly increasing epoch `>= 1`. Any worker report or store write
/// carrying an older or closed epoch is rejected.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EpochFence {
    #[serde(default)]
    pub high_water: u32,
    #[serde(default)]
    pub steps: BTreeMap<StepId, StepLease>,
}

impl EpochFence {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.high_water == 0 && self.steps.is_empty()
    }

    /// Current highest epoch issued in the run (`0` before any dispatch).
    pub fn run_epoch(&self) -> u32 {
        self.high_water
    }

    /// Highest epoch ever issued to `step_id` (`0` if never dispatched).
    pub fn step_epoch(&self, step_id: &str) -> u32 {
        self.steps.get(step_id).map_or(0, |l| l.issued)
    }

    /// Currently active epoch for `step_id`, if any.
    pub fn active_epoch(&self, step_id: &str) -> Option<u32> {
        self.steps.get(step_id).and_then(|l| l.active)
    }

    /// Issues a new strictly greater epoch for `step_id`, superseding any prior attempt.
    pub fn issue(&mut self, step_id: &str) -> u32 {
        self.high_water = self.high_water.checked_add(1).expect("epoch counter overflow");
        let epoch = self.high_water;
        self.steps.insert(
            step_id.to_owned(),
            StepLease {
                issued: epoch,
                active: Some(epoch),
            },
        );
        epoch
    }

    /// Issues a new epoch for `step_id` and stamps it onto `packet.epoch`.
    pub fn issue_for_packet(&mut self, step_id: &str, packet: &mut TaskPacket) -> u32 {
        let epoch = self.issue(step_id);
        packet.epoch = epoch;
        epoch
    }

    /// Closes the active lease for `step_id` without resetting `issued`, so late reports for that epoch are rejected.
    pub fn retire(&mut self, step_id: &str) -> Option<u32> {
        self.steps.get_mut(step_id).and_then(|lease| lease.active.take())
    }

    /// Retires all currently active step leases (e.g., on run pause, cancel, or crash recovery).
    pub fn retire_all(&mut self) {
        for lease in self.steps.values_mut() {
            lease.active = None;
        }
    }

    /// Verifies that `epoch` is the currently active epoch for `step_id`.
    pub fn verify(&self, step_id: &str, epoch: u32) -> Result<(), EpochError> {
        let Some(lease) = self.steps.get(step_id) else {
            return Err(EpochError::NoActiveEpoch {
                step_id: step_id.to_owned(),
                got: epoch,
            });
        };
        if lease.issued == 0 {
            return Err(EpochError::NoActiveEpoch {
                step_id: step_id.to_owned(),
                got: epoch,
            });
        }
        if epoch == 0 || epoch < lease.issued {
            return Err(EpochError::StaleEpoch {
                step_id: step_id.to_owned(),
                got: epoch,
                expected: lease.issued,
            });
        }
        if epoch > lease.issued {
            return Err(EpochError::FutureEpoch {
                step_id: step_id.to_owned(),
                got: epoch,
                current: lease.issued,
            });
        }
        if lease.active == Some(epoch) {
            Ok(())
        } else {
            Err(EpochError::NoActiveEpoch {
                step_id: step_id.to_owned(),
                got: epoch,
            })
        }
    }

    /// Verifies `epoch` and immediately retires it so the same epoch cannot report twice.
    pub fn verify_and_retire(&mut self, step_id: &str, epoch: u32) -> Result<(), EpochError> {
        self.verify(step_id, epoch)?;
        self.retire(step_id);
        Ok(())
    }

    /// Checks a worker result whose worker echoes `epoch` (rejecting `epoch == 0` strictly).
    pub fn verify_strict_result(&self, step_id: &str, result: &WorkerResult) -> Result<u32, EpochError> {
        self.verify(step_id, result.epoch)?;
        Ok(result.epoch)
    }

    /// Checks a worker result given the `dispatched_epoch` the executor handed to it.
    ///
    /// Legacy test workers that leave `result.epoch == 0` fall back to `dispatched_epoch`, while any non-zero
    /// `result.epoch` is checked directly (catching mismatched or stale echoed epochs).
    pub fn verify_dispatched_result(
        &self,
        step_id: &str,
        dispatched_epoch: u32,
        result: &WorkerResult,
    ) -> Result<u32, EpochError> {
        let effective = if result.epoch != 0 { result.epoch } else { dispatched_epoch };
        self.verify(step_id, effective)?;
        Ok(effective)
    }

    /// Checks that `epoch` matches the run's current `high_water` epoch (`> 0`).
    pub fn check_run_epoch(&self, epoch: u32) -> Result<(), EpochError> {
        if self.high_water == 0 || epoch != self.high_water {
            return Err(EpochError::StaleRunEpoch {
                got: epoch,
                expected: self.high_water,
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FencedWriteError {
    #[error(transparent)]
    Epoch(#[from] EpochError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("run '{0}' not found")]
    NotFound(String),
    #[error("fenced write rejected: {0}")]
    Rejected(String),
}

/// Performs an epoch-fenced read-modify-save against `RunStore` using optimistic version preconditions.
///
/// Rejects writes whose `worker_epoch` is stale or closed in the persisted `RunRecord` before mutating or saving.
pub fn fenced_save_run(
    store: &dyn RunStore,
    run_id: &str,
    step_id: &str,
    worker_epoch: u32,
    mutate: impl FnOnce(&mut RunRecord) -> Result<(), String>,
) -> Result<(RunRecord, u64), FencedWriteError> {
    let Some((mut record, version)) = load_run(store, run_id)? else {
        return Err(FencedWriteError::NotFound(run_id.to_owned()));
    };
    record.epochs.verify(step_id, worker_epoch)?;
    mutate(&mut record).map_err(FencedWriteError::Rejected)?;
    let new_version = save_run(store, &record, Some(version))?;
    Ok((record, new_version))
}

/// Accepts a worker's `WorkerResult` only if `result.epoch` matches the currently active epoch for `step_id`
/// in the persisted `RunRecord`, retires that epoch to prevent replay, and commits with a version precondition.
pub fn fenced_commit_result(
    store: &dyn RunStore,
    run_id: &str,
    step_id: &str,
    result: &WorkerResult,
    mutate: impl FnOnce(&mut RunRecord, &WorkerResult) -> Result<(), String>,
) -> Result<(RunRecord, u64), FencedWriteError> {
    let Some((mut record, version)) = load_run(store, run_id)? else {
        return Err(FencedWriteError::NotFound(run_id.to_owned()));
    };
    record.epochs.verify_strict_result(step_id, result)?;
    mutate(&mut record, result).map_err(FencedWriteError::Rejected)?;
    record.epochs.retire(step_id);
    let new_version = save_run(store, &record, Some(version))?;
    Ok((record, new_version))
}
