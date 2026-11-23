//! Ensure-pattern steps: idempotent pre-checks against `RunStore`, verifiable postconditions after execution,
//! version-preconditioned commits, and crash-resume fast-forward (`06-self-healing.md`, milestone M6b).

use std::future::Future;

use harness_protocol::{RunEvent, RunEventKind};
use harness_store::{EventLog, RunStore, StoreError};
use serde_json::{Value, json};

use crate::epoch::EpochError;
use crate::record::{RunRecord, load_run, save_run};
use crate::recovery::{RecoveryEvent, RecoveryState, StepRecovery, TransitionError};
use crate::types::{StepId, StepStatus};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsureOutcome<T = ()> {
    /// The postcondition already held in `RunStore`; execution was skipped idempotently.
    Skipped { step_id: StepId, version: u64 },
    /// Preconditions held, execution ran, postcondition verified, and the record committed at `version`.
    Applied { step_id: StepId, version: u64, value: T },
}

impl<T> EnsureOutcome<T> {
    pub fn is_skipped(&self) -> bool {
        matches!(self, Self::Skipped { .. })
    }

    pub fn is_applied(&self) -> bool {
        matches!(self, Self::Applied { .. })
    }

    pub fn version(&self) -> u64 {
        match self {
            Self::Skipped { version, .. } | Self::Applied { version, .. } => *version,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnsureError {
    #[error("precondition check failed for step '{step_id}': {reason}")]
    PreconditionFailed { step_id: String, reason: String },
    #[error("postcondition verification failed for step '{step_id}': {reason}")]
    PostconditionFailed { step_id: String, reason: String },
    #[error(transparent)]
    Epoch(#[from] EpochError),
    #[error(transparent)]
    Transition(#[from] TransitionError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("run '{0}' not found")]
    NotFound(String),
    #[error("step execution failed: {0}")]
    ActionFailed(String),
}

fn log_ensure_event(events: Option<&dyn EventLog>, run_id: &str, step_id: &str, outcome: &str, detail: Value) {
    let Some(events) = events else { return };
    let mut payload = serde_json::Map::new();
    payload.insert("step_id".into(), Value::String(step_id.to_owned()));
    payload.insert("ensure".into(), Value::String(outcome.to_owned()));
    if let Value::Object(extra) = detail {
        payload.extend(extra);
    }
    let _ = events.append("orchestrator_event", &RunEvent::to_value(RunEventKind::StepCheck, run_id, Value::Object(payload)));
}

/// Runs one synchronous ensure-pattern step against `RunStore`:
/// 1. Loads `(record, version)` from `store`.
/// 2. If `postcondition(&record)` already holds, logs `skipped` (when `events` is `Some`) and returns [`EnsureOutcome::Skipped`].
/// 3. Checks `precondition(&record)` and optional `expected_epoch`.
/// 4. Runs `apply(&mut record)`.
/// 5. Verifies `postcondition(&record)` holds after execution.
/// 6. Commits `record` with `Some(version)` (version precondition).
#[allow(clippy::too_many_arguments)]
pub fn ensure_sync<T>(
    store: &dyn RunStore,
    events: Option<&dyn EventLog>,
    run_id: &str,
    step_id: &str,
    expected_epoch: Option<u32>,
    postcondition: impl Fn(&RunRecord) -> bool,
    precondition: impl Fn(&RunRecord) -> Result<(), String>,
    apply: impl FnOnce(&mut RunRecord) -> Result<T, String>,
) -> Result<EnsureOutcome<T>, EnsureError> {
    let Some((mut record, version)) = load_run(store, run_id)? else {
        return Err(EnsureError::NotFound(run_id.to_owned()));
    };
    if postcondition(&record) {
        log_ensure_event(events, run_id, step_id, "skipped", json!({"version": version}));
        return Ok(EnsureOutcome::Skipped {
            step_id: step_id.to_owned(),
            version,
        });
    }
    if let Some(epoch) = expected_epoch {
        record.epochs.verify(step_id, epoch)?;
    }
    precondition(&record).map_err(|reason| EnsureError::PreconditionFailed {
        step_id: step_id.to_owned(),
        reason,
    })?;
    let value = apply(&mut record).map_err(EnsureError::ActionFailed)?;
    if !postcondition(&record) {
        return Err(EnsureError::PostconditionFailed {
            step_id: step_id.to_owned(),
            reason: "postcondition did not hold after execution".into(),
        });
    }
    let new_version = save_run(store, &record, Some(version))?;
    log_ensure_event(events, run_id, step_id, "applied", json!({"version": new_version}));
    Ok(EnsureOutcome::Applied {
        step_id: step_id.to_owned(),
        version: new_version,
        value,
    })
}

/// Async version of [`ensure_sync`] for worker-backed steps: checks postcondition and precondition before awaiting
/// `action`, then verifies postcondition and commits with the pre-read `version` precondition.
#[allow(clippy::too_many_arguments)]
pub async fn ensure_async<T, Fut, Apply>(
    store: &dyn RunStore,
    events: Option<&dyn EventLog>,
    run_id: &str,
    step_id: &str,
    expected_epoch: Option<u32>,
    postcondition: impl Fn(&RunRecord) -> bool,
    precondition: impl Fn(&RunRecord) -> Result<(), String>,
    action: impl FnOnce(&RunRecord) -> Fut,
) -> Result<EnsureOutcome<T>, EnsureError>
where
    Fut: Future<Output = Result<(T, Apply), String>>,
    Apply: FnOnce(&mut RunRecord) -> Result<(), String>,
{
    let Some((mut record, version)) = load_run(store, run_id)? else {
        return Err(EnsureError::NotFound(run_id.to_owned()));
    };
    if postcondition(&record) {
        log_ensure_event(events, run_id, step_id, "skipped", json!({"version": version}));
        return Ok(EnsureOutcome::Skipped {
            step_id: step_id.to_owned(),
            version,
        });
    }
    if let Some(epoch) = expected_epoch {
        record.epochs.verify(step_id, epoch)?;
    }
    precondition(&record).map_err(|reason| EnsureError::PreconditionFailed {
        step_id: step_id.to_owned(),
        reason,
    })?;
    let (value, apply) = action(&record).await.map_err(EnsureError::ActionFailed)?;
    apply(&mut record).map_err(EnsureError::ActionFailed)?;
    if !postcondition(&record) {
        return Err(EnsureError::PostconditionFailed {
            step_id: step_id.to_owned(),
            reason: "postcondition did not hold after execution".into(),
        });
    }
    let new_version = save_run(store, &record, Some(version))?;
    log_ensure_event(events, run_id, step_id, "applied", json!({"version": new_version}));
    Ok(EnsureOutcome::Applied {
        step_id: step_id.to_owned(),
        version: new_version,
        value,
    })
}

/// Syncs a step's legacy `plan["steps"][i]["status"]` field in `RunRecord` from its [`StepRecovery`] state.
pub fn sync_plan_step_status(record: &mut RunRecord, step_id: &str) {
    let Some(rec) = record.step_recovery.get(step_id) else { return };
    let mapping = rec.legacy_mapping(false);
    let Some(steps) = record
        .plan
        .as_mut()
        .and_then(|p| p.get_mut("steps"))
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for step in steps {
        if step.get("step_id").and_then(Value::as_str) == Some(step_id) {
            step["status"] = Value::String(mapping.step_status.as_str().to_owned());
            if let Some(w) = &rec.worker {
                step["worker"] = Value::String(w.clone());
            }
            step["attempts"] = json!(rec.attempts);
            break;
        }
    }
}

/// Ensures one recovery state-machine edge for `step_id`:
/// - Reads `RunRecord` and its version from `RunStore`.
/// - If `target` (or `Done`) already holds in `step_recovery[step_id]`, returns `Skipped` (and records `"skipped"`).
/// - Otherwise applies `event`, updates `epochs` and `plan["steps"]` status, verifies postcondition, and commits with
///   `Some(version)`.
pub fn ensure_recovery_edge(
    store: &dyn RunStore,
    events: Option<&dyn EventLog>,
    run_id: &str,
    step_id: &str,
    target: RecoveryState,
    event: RecoveryEvent,
) -> Result<EnsureOutcome<RecoveryState>, EnsureError> {
    let Some((mut record, version)) = load_run(store, run_id)? else {
        return Err(EnsureError::NotFound(run_id.to_owned()));
    };
    let current = record
        .step_recovery
        .get(step_id)
        .map_or(RecoveryState::Pending, |r| r.state);
    if current == target || (target != RecoveryState::Done && current == RecoveryState::Done) {
        log_ensure_event(events, run_id, step_id, "skipped", json!({"state": current.as_str(), "target": target.as_str()}));
        return Ok(EnsureOutcome::Skipped {
            step_id: step_id.to_owned(),
            version,
        });
    }
    let next_state = {
        let entry = record
            .step_recovery
            .entry(step_id.to_owned())
            .or_insert_with(|| StepRecovery::new(step_id));
        let next = entry.apply(event)?;
        if matches!(
            next,
            RecoveryState::Done
                | RecoveryState::Crashed
                | RecoveryState::Paused
                | RecoveryState::Cancelled
                | RecoveryState::RolledBack
                | RecoveryState::Parked
                | RecoveryState::AttemptFailed
        ) {
            record.epochs.retire(step_id);
        }
        next
    };
    if next_state != target {
        return Err(EnsureError::PostconditionFailed {
            step_id: step_id.to_owned(),
            reason: format!("expected state '{target}', got '{next_state}'"),
        });
    }
    sync_plan_step_status(&mut record, step_id);
    let new_version = save_run(store, &record, Some(version))?;
    log_ensure_event(events, run_id, step_id, "applied", json!({"state": next_state.as_str(), "version": new_version}));
    Ok(EnsureOutcome::Applied {
        step_id: step_id.to_owned(),
        version: new_version,
        value: next_state,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FastForwardPlan {
    /// Steps whose postconditions already hold (`Done` / `Completed` / `Skipped`) and are fast-forwarded past.
    pub skipped: Vec<StepId>,
    /// The first step that still needs execution or recovery, if any.
    pub next: Option<StepId>,
}

/// Computes which plan steps are already satisfied and which step `resume` should enter next.
pub fn fast_forward_steps(record: &RunRecord) -> FastForwardPlan {
    let mut plan = FastForwardPlan::default();
    let Some(steps) = record
        .plan
        .as_ref()
        .and_then(|p| p.get("steps"))
        .and_then(Value::as_array)
    else {
        for (sid, rec) in &record.step_recovery {
            if rec.state == RecoveryState::Done {
                plan.skipped.push(sid.clone());
            } else if plan.next.is_none() && !rec.state.is_terminal() {
                plan.next = Some(sid.clone());
            }
        }
        return plan;
    };

    for step in steps {
        let Some(sid) = step.get("step_id").and_then(Value::as_str) else { continue };
        let done_by_recovery = record
            .step_recovery
            .get(sid)
            .is_some_and(|r| r.state == RecoveryState::Done);
        let done_by_status = step
            .get("status")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<StepStatus>().ok())
            .is_some_and(StepStatus::is_done);
        if done_by_recovery || done_by_status {
            plan.skipped.push(sid.to_owned());
        } else if plan.next.is_none() {
            plan.next = Some(sid.to_owned());
        }
    }
    plan
}

/// On resume after a process crash/restart, transitions any step left in `Running` or `Verifying` through
/// `Crashed -> Reverted -> AttemptFailed -> Pending` (or `Recovering` if 3 attempts failed), retires stale epochs,
/// and commits atomically with a version precondition.
pub fn reconcile_crashed_on_resume(
    store: &dyn RunStore,
    events: Option<&dyn EventLog>,
    run_id: &str,
) -> Result<Vec<StepId>, EnsureError> {
    let Some((mut record, version)) = load_run(store, run_id)? else {
        return Err(EnsureError::NotFound(run_id.to_owned()));
    };
    let mut reconciled = Vec::new();
    let step_ids: Vec<String> = record
        .step_recovery
        .iter()
        .filter(|(_, r)| matches!(r.state, RecoveryState::Running | RecoveryState::Verifying))
        .map(|(k, _)| k.clone())
        .collect();
    for sid in step_ids {
        record.epochs.retire(&sid);
        let rec = record.step_recovery.get_mut(&sid).expect("collected key");
        if rec.state == RecoveryState::Verifying {
            rec.apply(RecoveryEvent::Verify {
                criteria_exit_zero: false,
                scope_clean: true,
                harvest_ok: false,
                base_diverged: false,
            })?;
        } else {
            rec.apply(RecoveryEvent::Crash {
                reason: "worker process died before reporting completion".into(),
            })?;
            rec.apply(RecoveryEvent::RestoreCheckpoint)?;
            rec.apply(RecoveryEvent::RevertComplete)?;
        }
        rec.apply(RecoveryEvent::AdvanceAttemptFailed { next_worker: None })?;
        sync_plan_step_status(&mut record, &sid);
        log_ensure_event(events, run_id, &sid, "reconciled_crash", json!({"state": record.step_recovery[&sid].state.as_str()}));
        reconciled.push(sid);
    }
    if !reconciled.is_empty() {
        save_run(store, &record, Some(version))?;
    }
    Ok(reconciled)
}
