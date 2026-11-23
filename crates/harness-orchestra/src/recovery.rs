//! Per-step recovery state machine, legacy state mapping, confirmed escalation, and escalation cap
//! (harness RFC `06-self-healing.md`, milestone M6b).

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::types::{RunState, StepId, StepStatus};

pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;
pub const DEFAULT_MAX_RECOVERIES: u32 = 2;
pub const DEFAULT_MAX_ESCALATIONS_PER_STEP: u32 = 1;
pub const DEFAULT_MAX_REPLANS_PER_RUN: u32 = 1;
pub const DEFAULT_BLOCKED_WAIT_S: f64 = 600.0;
pub const CONFIRMED_ESCALATION_STREAK: u32 = 2;

/// Every per-step state in the `06-self-healing.md` recovery state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryState {
    #[default]
    Pending,
    Running,
    Verifying,
    Parked,
    Crashed,
    Reverted,
    AttemptFailed,
    Recovering,
    Escalating,
    RolledBack,
    Paused,
    NeedsReplan,
    Done,
    Cancelled,
    BudgetExhausted,
}

/// Legacy `(StepStatus, RunState)` mapping from `06-self-healing.md` ("Mapping to today's states").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegacyMapping {
    pub step_status: StepStatus,
    pub run_state: RunState,
    pub emits_needs_you: bool,
    pub pause_reason: Option<&'static str>,
}

impl RecoveryState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Verifying => "verifying",
            Self::Parked => "parked",
            Self::Crashed => "crashed",
            Self::Reverted => "reverted",
            Self::AttemptFailed => "attempt_failed",
            Self::Recovering => "recovering",
            Self::Escalating => "escalating",
            Self::RolledBack => "rolled_back",
            Self::Paused => "paused",
            Self::NeedsReplan => "needs_replan",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
            Self::BudgetExhausted => "budget_exhausted",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::NeedsReplan | Self::Done | Self::Cancelled | Self::BudgetExhausted
        )
    }

    pub fn to_step_status(self) -> StepStatus {
        match self {
            Self::Pending => StepStatus::Pending,
            Self::Running => StepStatus::Running,
            Self::Verifying => StepStatus::Verifying,
            Self::Parked => StepStatus::Parked,
            Self::Crashed => StepStatus::Crashed,
            Self::Reverted => StepStatus::Reverted,
            Self::AttemptFailed => StepStatus::AttemptFailed,
            Self::Recovering => StepStatus::Recovering,
            Self::Escalating => StepStatus::Escalating,
            Self::RolledBack => StepStatus::RolledBack,
            Self::Paused => StepStatus::Paused,
            Self::NeedsReplan => StepStatus::NeedsReplan,
            Self::Done => StepStatus::Completed,
            Self::Cancelled => StepStatus::Cancelled,
            Self::BudgetExhausted => StepStatus::BudgetExhausted,
        }
    }

    /// Maps this diagram state to today's persisted `(StepStatus, RunState)` strings per `06-self-healing.md`.
    pub fn legacy_mapping(self, retries_left: bool, last_step_status: StepStatus, is_last_step: bool) -> LegacyMapping {
        match self {
            Self::Pending => LegacyMapping {
                step_status: StepStatus::Pending,
                run_state: RunState::Execute,
                emits_needs_you: false,
                pause_reason: None,
            },
            Self::Running
            | Self::Verifying
            | Self::Escalating
            | Self::Recovering
            | Self::Crashed
            | Self::Reverted => LegacyMapping {
                step_status: StepStatus::Running,
                run_state: RunState::Execute,
                emits_needs_you: false,
                pause_reason: None,
            },
            Self::AttemptFailed => {
                if retries_left {
                    LegacyMapping {
                        step_status: StepStatus::Running,
                        run_state: RunState::Execute,
                        emits_needs_you: false,
                        pause_reason: None,
                    }
                } else {
                    LegacyMapping {
                        step_status: StepStatus::Failed,
                        run_state: RunState::Failed,
                        emits_needs_you: false,
                        pause_reason: None,
                    }
                }
            }
            Self::Parked => LegacyMapping {
                step_status: StepStatus::Blocked,
                run_state: RunState::Execute,
                emits_needs_you: true,
                pause_reason: None,
            },
            Self::Paused => LegacyMapping {
                step_status: StepStatus::Running,
                run_state: RunState::Paused,
                emits_needs_you: false,
                pause_reason: None,
            },
            Self::RolledBack => LegacyMapping {
                step_status: StepStatus::Pending,
                run_state: RunState::Paused,
                emits_needs_you: false,
                pause_reason: Some("usage_low"),
            },
            Self::Done => LegacyMapping {
                step_status: StepStatus::Completed,
                run_state: if is_last_step { RunState::Audit } else { RunState::Execute },
                emits_needs_you: false,
                pause_reason: None,
            },
            Self::NeedsReplan => LegacyMapping {
                step_status: StepStatus::Failed,
                run_state: RunState::Failed,
                emits_needs_you: false,
                pause_reason: None,
            },
            Self::Cancelled => LegacyMapping {
                step_status: last_step_status,
                run_state: RunState::Cancelled,
                emits_needs_you: false,
                pause_reason: None,
            },
            Self::BudgetExhausted => LegacyMapping {
                step_status: StepStatus::Pending,
                run_state: RunState::BudgetExhausted,
                emits_needs_you: false,
                pause_reason: None,
            },
        }
    }
}

impl fmt::Display for RecoveryState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<RecoveryState> for StepStatus {
    fn from(value: RecoveryState) -> Self {
        value.to_step_status()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("step status '{0}' has no direct recovery state")]
pub struct UnsupportedStepStatus(pub StepStatus);

impl TryFrom<StepStatus> for RecoveryState {
    type Error = UnsupportedStepStatus;

    fn try_from(value: StepStatus) -> Result<Self, Self::Error> {
        match value {
            StepStatus::Pending => Ok(Self::Pending),
            StepStatus::Running => Ok(Self::Running),
            StepStatus::Verifying => Ok(Self::Verifying),
            StepStatus::Parked | StepStatus::Blocked => Ok(Self::Parked),
            StepStatus::Crashed => Ok(Self::Crashed),
            StepStatus::Reverted => Ok(Self::Reverted),
            StepStatus::AttemptFailed | StepStatus::Failed => Ok(Self::AttemptFailed),
            StepStatus::Recovering => Ok(Self::Recovering),
            StepStatus::Escalating => Ok(Self::Escalating),
            StepStatus::RolledBack => Ok(Self::RolledBack),
            StepStatus::Paused => Ok(Self::Paused),
            StepStatus::NeedsReplan => Ok(Self::NeedsReplan),
            StepStatus::Completed | StepStatus::Skipped => Ok(Self::Done),
            StepStatus::Cancelled => Ok(Self::Cancelled),
            StepStatus::BudgetExhausted => Ok(Self::BudgetExhausted),
            StepStatus::Partial => Err(UnsupportedStepStatus(value)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecoveryLimits {
    pub max_attempts: u32,
    pub max_recoveries: u32,
    pub max_escalations_per_step: u32,
    pub blocked_wait_s: f64,
}

impl Default for RecoveryLimits {
    fn default() -> Self {
        Self {
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            max_recoveries: DEFAULT_MAX_RECOVERIES,
            max_escalations_per_step: DEFAULT_MAX_ESCALATIONS_PER_STEP,
            blocked_wait_s: DEFAULT_BLOCKED_WAIT_S,
        }
    }
}

/// One stage-scorer observation used to gate confirmed escalation (`06-self-healing.md`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StageObservation {
    pub category: String,
    pub score: f64,
    pub threshold: f64,
    pub evidence_id: String,
}

/// Confirms escalation only when stage score exceeds threshold twice in a row, for the same category, with fresh
/// evidence each time.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StageScoreTracker {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_category: Option<String>,
    #[serde(default)]
    pub streak: u32,
    #[serde(default)]
    pub seen_evidence: BTreeSet<String>,
}

impl StageScoreTracker {
    pub fn observe(&mut self, obs: &StageObservation) -> bool {
        if obs.score <= obs.threshold {
            self.streak = 0;
            self.last_category = None;
            return false;
        }
        if obs.evidence_id.is_empty() || !self.seen_evidence.insert(obs.evidence_id.clone()) {
            return false;
        }
        if self.last_category.as_deref() == Some(obs.category.as_str()) {
            self.streak += 1;
        } else {
            self.last_category = Some(obs.category.clone());
            self.streak = 1;
        }
        self.streak >= CONFIRMED_ESCALATION_STREAK
    }

    pub fn reset(&mut self) {
        self.last_category = None;
        self.streak = 0;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VerifyFailure {
    CriteriaFailed(String),
    OutOfScopeWrite(Vec<String>),
    BaseDiverged(String),
}

impl fmt::Display for VerifyFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CriteriaFailed(why) => write!(f, "criteria failed: {why}"),
            Self::OutOfScopeWrite(files) => write!(f, "out-of-scope writes: {}", files.join(", ")),
            Self::BaseDiverged(why) => write!(f, "base diverged: {why}"),
        }
    }
}

/// Every transition input in the `06-self-healing.md` per-step recovery state machine.
#[derive(Debug, Clone, PartialEq)]
pub enum RecoveryEvent {
    Dispatch {
        deps_done: bool,
        scope_disjoint: bool,
        pool_hard: bool,
        budget_spent: bool,
        worker: String,
        epoch: u32,
    },
    WorkerDone {
        epoch: u32,
    },
    Verify {
        criteria_exit_zero: bool,
        scope_clean: bool,
        harvest_ok: bool,
        base_diverged: bool,
    },
    VerifyFailed(VerifyFailure),
    Park {
        reason: String,
    },
    Crash {
        reason: String,
    },
    RestoreCheckpoint,
    RevertComplete,
    RateLimited {
        handoff_written: bool,
        reason: String,
    },
    PoolRecovered,
    Pause,
    Resume {
        epoch: u32,
    },
    Cancel,
    ObserveStageScore(StageObservation),
    ResolveEscalation {
        stronger_worker: Option<String>,
        epoch: u32,
    },
    AnswerArrived {
        answer: String,
        within_wait_window: bool,
        epoch: u32,
    },
    WaitWindowElapsed,
    AdvanceAttemptFailed {
        next_worker: Option<String>,
    },
    ResolveRecovery {
        strongest_worker: Option<String>,
        epoch: u32,
    },
}

impl RecoveryEvent {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Dispatch { .. } => "dispatch",
            Self::WorkerDone { .. } => "worker_done",
            Self::Verify { .. } => "verify",
            Self::VerifyFailed(_) => "verify_failed",
            Self::Park { .. } => "park",
            Self::Crash { .. } => "crash",
            Self::RestoreCheckpoint => "restore_checkpoint",
            Self::RevertComplete => "revert_complete",
            Self::RateLimited { .. } => "rate_limited",
            Self::PoolRecovered => "pool_recovered",
            Self::Pause => "pause",
            Self::Resume { .. } => "resume",
            Self::Cancel => "cancel",
            Self::ObserveStageScore(_) => "observe_stage_score",
            Self::ResolveEscalation { .. } => "resolve_escalation",
            Self::AnswerArrived { .. } => "answer_arrived",
            Self::WaitWindowElapsed => "wait_window_elapsed",
            Self::AdvanceAttemptFailed { .. } => "advance_attempt_failed",
            Self::ResolveRecovery { .. } => "resolve_recovery",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransitionError {
    #[error("step is already in terminal state '{0}'")]
    TerminalState(RecoveryState),
    #[error("invalid transition from '{from}' on event '{event}'")]
    InvalidTransition { from: RecoveryState, event: &'static str },
    #[error("precondition failed: {0}")]
    PreconditionFailed(String),
    #[error("stale worker epoch: got {got}, expected {expected}")]
    StaleEpoch { got: u32, expected: u32 },
    #[error("escalation cap reached for step '{step_id}' (max {cap})")]
    EscalationCapReached { step_id: String, cap: u32 },
}

/// Stateful per-step recovery machine following `06-self-healing.md`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepRecovery {
    pub step_id: StepId,
    #[serde(default)]
    pub state: RecoveryState,
    /// Failed attempts counted against `limits.max_attempts` (default 3).
    #[serde(default)]
    pub attempts: u32,
    /// Total worker dispatches (including paused/rolled-back/escalated dispatches).
    #[serde(default)]
    pub dispatches: u32,
    /// Strongest-worker recoveries used against `limits.max_recoveries` (default 2).
    #[serde(default)]
    pub recoveries: u32,
    /// Stronger-worker escalations used against `limits.max_escalations_per_step` (default 1).
    #[serde(default)]
    pub escalations: u32,
    #[serde(default)]
    pub limits: RecoveryLimits,
    #[serde(default)]
    pub active_epoch: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    #[serde(default)]
    pub failed_workers: Vec<String>,
    #[serde(default)]
    pub last_legacy_status: StepStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reason: Option<String>,
    #[serde(default)]
    pub score_tracker: StageScoreTracker,
    #[serde(default)]
    pub history: Vec<RecoveryState>,
}

impl StepRecovery {
    pub fn new(step_id: impl Into<String>) -> Self {
        Self::with_limits(step_id, RecoveryLimits::default())
    }

    pub fn with_limits(step_id: impl Into<String>, limits: RecoveryLimits) -> Self {
        Self {
            step_id: step_id.into(),
            state: RecoveryState::Pending,
            attempts: 0,
            dispatches: 0,
            recoveries: 0,
            escalations: 0,
            limits,
            active_epoch: 0,
            worker: None,
            failed_workers: Vec::new(),
            last_legacy_status: StepStatus::Pending,
            last_reason: None,
            score_tracker: StageScoreTracker::default(),
            history: vec![RecoveryState::Pending],
        }
    }

    pub fn retries_left(&self) -> bool {
        self.attempts < self.limits.max_attempts || self.recoveries < self.limits.max_recoveries
    }

    pub fn can_escalate_to_worker(&self) -> bool {
        self.escalations < self.limits.max_escalations_per_step
    }

    pub fn escalations_remaining(&self) -> u32 {
        self.limits.max_escalations_per_step.saturating_sub(self.escalations)
    }

    pub fn legacy_mapping(&self, is_last_step: bool) -> LegacyMapping {
        self.state.legacy_mapping(self.retries_left(), self.last_legacy_status, is_last_step)
    }

    fn set_state(&mut self, next: RecoveryState) {
        if next != RecoveryState::Cancelled {
            self.last_legacy_status = next.legacy_mapping(self.retries_left(), self.last_legacy_status, false).step_status;
        }
        self.state = next;
        self.history.push(next);
    }

    fn record_failed_worker(&mut self) {
        if let Some(w) = &self.worker
            && !self.failed_workers.contains(w)
        {
            self.failed_workers.push(w.clone());
        }
    }

    /// Explicitly attempts to escalate from `Escalating` to a stronger worker, failing with
    /// [`TransitionError::EscalationCapReached`] if the per-step escalation cap has already been hit.
    pub fn escalate_to_worker(&mut self, worker: impl Into<String>, epoch: u32) -> Result<RecoveryState, TransitionError> {
        if self.state != RecoveryState::Escalating {
            return Err(TransitionError::InvalidTransition {
                from: self.state,
                event: "escalate_to_worker",
            });
        }
        if !self.can_escalate_to_worker() {
            return Err(TransitionError::EscalationCapReached {
                step_id: self.step_id.clone(),
                cap: self.limits.max_escalations_per_step,
            });
        }
        if epoch == 0 {
            return Err(TransitionError::PreconditionFailed("epoch must be >= 1".into()));
        }
        self.escalations += 1;
        self.dispatches += 1;
        self.active_epoch = epoch;
        self.worker = Some(worker.into());
        self.score_tracker.reset();
        self.set_state(RecoveryState::Running);
        Ok(self.state)
    }

    pub fn apply(&mut self, event: RecoveryEvent) -> Result<RecoveryState, TransitionError> {
        if self.state.is_terminal() {
            return Err(TransitionError::TerminalState(self.state));
        }
        let event_name = event.name();
        match (self.state, event) {
            (
                RecoveryState::Pending,
                RecoveryEvent::Dispatch {
                    deps_done,
                    scope_disjoint,
                    pool_hard,
                    budget_spent,
                    worker,
                    epoch,
                },
            ) => {
                if pool_hard || budget_spent {
                    self.last_reason = Some(if budget_spent {
                        "budget spent".into()
                    } else {
                        "pool hard limit reached".into()
                    });
                    self.set_state(RecoveryState::BudgetExhausted);
                    return Ok(self.state);
                }
                if !deps_done {
                    return Err(TransitionError::PreconditionFailed("dependencies not done".into()));
                }
                if !scope_disjoint {
                    return Err(TransitionError::PreconditionFailed("scope overlaps active step".into()));
                }
                if epoch == 0 {
                    return Err(TransitionError::PreconditionFailed("epoch must be >= 1".into()));
                }
                self.dispatches += 1;
                self.active_epoch = epoch;
                self.worker = Some(worker);
                self.set_state(RecoveryState::Running);
            }
            (RecoveryState::Running, RecoveryEvent::WorkerDone { epoch }) => {
                if self.active_epoch == 0 || epoch != self.active_epoch {
                    return Err(TransitionError::StaleEpoch {
                        got: epoch,
                        expected: self.active_epoch,
                    });
                }
                self.set_state(RecoveryState::Verifying);
            }
            (
                RecoveryState::Verifying,
                RecoveryEvent::Verify {
                    criteria_exit_zero,
                    scope_clean,
                    harvest_ok,
                    base_diverged,
                },
            ) => {
                if criteria_exit_zero && scope_clean && harvest_ok && !base_diverged {
                    self.set_state(RecoveryState::Done);
                } else {
                    self.attempts += 1;
                    self.record_failed_worker();
                    self.last_reason = Some(if !scope_clean {
                        "out of scope write".into()
                    } else if base_diverged {
                        "base diverged".into()
                    } else if !harvest_ok {
                        "harvest conflict".into()
                    } else {
                        "criteria failed".into()
                    });
                    self.set_state(RecoveryState::AttemptFailed);
                }
            }
            (RecoveryState::Verifying, RecoveryEvent::VerifyFailed(failure)) => {
                self.attempts += 1;
                self.record_failed_worker();
                self.last_reason = Some(failure.to_string());
                self.set_state(RecoveryState::AttemptFailed);
            }
            (RecoveryState::Running, RecoveryEvent::Park { reason }) => {
                self.last_reason = Some(reason);
                self.set_state(RecoveryState::Parked);
            }
            (RecoveryState::Running, RecoveryEvent::Crash { reason }) => {
                self.last_reason = Some(reason);
                self.set_state(RecoveryState::Crashed);
            }
            (RecoveryState::Crashed, RecoveryEvent::RestoreCheckpoint) => {
                self.set_state(RecoveryState::Reverted);
            }
            (RecoveryState::Reverted, RecoveryEvent::RevertComplete) => {
                self.attempts += 1;
                self.record_failed_worker();
                self.set_state(RecoveryState::AttemptFailed);
            }
            (
                RecoveryState::Running,
                RecoveryEvent::RateLimited {
                    handoff_written,
                    reason,
                },
            ) => {
                if !handoff_written {
                    return Err(TransitionError::PreconditionFailed(
                        "handoff must be written before rollback".into(),
                    ));
                }
                self.last_reason = Some(reason);
                self.set_state(RecoveryState::RolledBack);
            }
            (RecoveryState::RolledBack, RecoveryEvent::PoolRecovered) => {
                self.set_state(RecoveryState::Pending);
            }
            (RecoveryState::Running, RecoveryEvent::Pause) => {
                self.last_reason = Some("paused at safe point".into());
                self.set_state(RecoveryState::Paused);
            }
            (RecoveryState::Paused, RecoveryEvent::Resume { epoch }) => {
                if epoch == 0 {
                    return Err(TransitionError::PreconditionFailed("epoch must be >= 1".into()));
                }
                self.dispatches += 1;
                self.active_epoch = epoch;
                self.set_state(RecoveryState::Running);
            }
            (RecoveryState::Running | RecoveryState::Paused, RecoveryEvent::Cancel) => {
                self.last_reason = Some("cancelled".into());
                self.set_state(RecoveryState::Cancelled);
            }
            (RecoveryState::Running, RecoveryEvent::ObserveStageScore(obs)) => {
                if self.score_tracker.observe(&obs) {
                    self.last_reason = Some(format!(
                        "confirmed escalation on category '{}' (score {} > {})",
                        obs.category, obs.score, obs.threshold
                    ));
                    self.set_state(RecoveryState::Escalating);
                }
            }
            (
                RecoveryState::Escalating,
                RecoveryEvent::ResolveEscalation {
                    stronger_worker,
                    epoch,
                },
            ) => {
                if let Some(worker) = stronger_worker.filter(|_| self.can_escalate_to_worker()) {
                    if epoch == 0 {
                        return Err(TransitionError::PreconditionFailed("epoch must be >= 1".into()));
                    }
                    self.escalations += 1;
                    self.dispatches += 1;
                    self.active_epoch = epoch;
                    self.worker = Some(worker);
                    self.score_tracker.reset();
                    self.set_state(RecoveryState::Running);
                } else {
                    self.score_tracker.reset();
                    self.last_reason = Some(if self.can_escalate_to_worker() {
                        "no stronger worker available; ask the person".into()
                    } else {
                        "escalation cap reached; ask the person".into()
                    });
                    self.set_state(RecoveryState::Parked);
                }
            }
            (
                RecoveryState::Parked,
                RecoveryEvent::AnswerArrived {
                    answer,
                    within_wait_window,
                    epoch,
                },
            ) => {
                if within_wait_window {
                    if answer.trim().is_empty() {
                        return Err(TransitionError::PreconditionFailed("answer cannot be empty".into()));
                    }
                    if epoch == 0 {
                        return Err(TransitionError::PreconditionFailed("epoch must be >= 1".into()));
                    }
                    self.dispatches += 1;
                    self.active_epoch = epoch;
                    self.last_reason = Some(format!("answered: {}", answer.trim()));
                    self.set_state(RecoveryState::Running);
                } else {
                    self.attempts += 1;
                    self.record_failed_worker();
                    self.last_reason = Some("wait window elapsed".into());
                    self.set_state(RecoveryState::AttemptFailed);
                }
            }
            (RecoveryState::Parked, RecoveryEvent::WaitWindowElapsed) => {
                self.attempts += 1;
                self.record_failed_worker();
                self.last_reason = Some("wait window elapsed".into());
                self.set_state(RecoveryState::AttemptFailed);
            }
            (RecoveryState::AttemptFailed, RecoveryEvent::AdvanceAttemptFailed { next_worker }) => {
                if self.attempts < self.limits.max_attempts {
                    if let Some(worker) = next_worker {
                        self.worker = Some(worker);
                    }
                    self.set_state(RecoveryState::Pending);
                } else {
                    self.set_state(RecoveryState::Recovering);
                }
            }
            (
                RecoveryState::Recovering,
                RecoveryEvent::ResolveRecovery {
                    strongest_worker,
                    epoch,
                },
            ) => {
                if self.recoveries < self.limits.max_recoveries
                    && let Some(worker) = strongest_worker
                {
                    if epoch == 0 {
                        return Err(TransitionError::PreconditionFailed("epoch must be >= 1".into()));
                    }
                    self.recoveries += 1;
                    self.dispatches += 1;
                    self.active_epoch = epoch;
                    self.worker = Some(worker);
                    self.set_state(RecoveryState::Running);
                } else {
                    self.last_reason = Some("step recoveries exhausted".into());
                    self.set_state(RecoveryState::NeedsReplan);
                }
            }
            (from, _) => {
                return Err(TransitionError::InvalidTransition {
                    from,
                    event: event_name,
                });
            }
        }
        Ok(self.state)
    }
}

/// Run-level replan budget: `NeedsReplan` hands control to the run level, which replans at most once per run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunReplanGate {
    #[serde(default)]
    pub replans: u32,
    #[serde(default = "default_max_replans")]
    pub max_replans: u32,
}

fn default_max_replans() -> u32 {
    DEFAULT_MAX_REPLANS_PER_RUN
}

impl Default for RunReplanGate {
    fn default() -> Self {
        Self {
            replans: 0,
            max_replans: DEFAULT_MAX_REPLANS_PER_RUN,
        }
    }
}

impl RunReplanGate {
    pub fn can_replan(&self) -> bool {
        self.replans < self.max_replans
    }

    pub fn request_replan(&mut self) -> Result<u32, TransitionError> {
        if self.can_replan() {
            self.replans += 1;
            Ok(self.replans)
        } else {
            Err(TransitionError::PreconditionFailed(format!(
                "run replan cap exhausted (max {})",
                self.max_replans
            )))
        }
    }
}
