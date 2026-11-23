//! `harness-orchestra`: L2 sans-I/O contracts for the multi-worker orchestrator (harness RFC M6a, M6b).
//!
//! * [`types`]     `Role`, `StepStatus`, `RunState` (from `harness-protocol`), `Extensions`, `Budget`, `Scope`, ids.
//! * [`worker`]    `Worker`, `TaskPacket`, `WorkerResult`, `WorkerEvent`, `EventSink`.
//! * [`quota`]     `QuotaLedger`, `Unit`, `PoolState`, `EnvelopeState`, `UsageOutcome`, `Allowance`, `Headroom`.
//! * [`record`]    `RunRecord`, `RunConfig`, `ConfigDrift`, `config_drift`, `HandoffStore`, `RunStore` helpers.
//! * [`transport`] `RunHandle`, `Transport`, `Channel`, `RunControls`, `Isolation`.
//! * [`epoch`]     H-11 monotonic epoch fencing and fenced `RunStore` commits.
//! * [`recovery`]  Per-step recovery state machine, legacy mapping, confirmed escalation, and escalation cap.
//! * [`ensure`]    Ensure-pattern steps, postcondition checks, versioned commits, and crash-resume fast-forward.

pub mod ensure;
pub mod epoch;
pub mod quota;
pub mod record;
pub mod recovery;
pub mod transport;
pub mod types;
pub mod worker;

pub use ensure::{
    EnsureError, EnsureOutcome, FastForwardPlan, ensure_async, ensure_recovery_edge, ensure_sync, fast_forward_steps,
    reconcile_crashed_on_resume, sync_plan_step_status,
};
pub use epoch::{EpochError, EpochFence, FencedWriteError, StepLease, fenced_commit_result, fenced_save_run};
pub use quota::{Allowance, EnvelopeState, Headroom, NoopQuota, PoolState, QuotaLedger, Unit, UsageOutcome};
pub use record::{ConfigDrift, HandoffStore, RunConfig, RunRecord, config_drift, load_run, recent_runs, save_run, short_id};
pub use recovery::{
    CONFIRMED_ESCALATION_STREAK, DEFAULT_BLOCKED_WAIT_S, DEFAULT_MAX_ATTEMPTS, DEFAULT_MAX_ESCALATIONS_PER_STEP,
    DEFAULT_MAX_RECOVERIES, DEFAULT_MAX_REPLANS_PER_RUN, LegacyMapping, RecoveryEvent, RecoveryLimits, RecoveryState,
    RunReplanGate, StageObservation, StageScoreTracker, StepRecovery, TransitionError, UnsupportedStepStatus,
    VerifyFailure,
};
pub use transport::{Channel, ControlRequest, Harvest, Isolation, RunControls, RunHandle, SandboxHandle, Transport, TransportError};
pub use types::{
    Budget, Extensions, Role, RunEvent, RunEventKind, RunId, RunState, Scope, StepId, StepStatus, TERMINAL, TaskId, UnknownRole, UnknownStepStatus,
    WorkerId,
};
pub use worker::{EventSink, GAVE_UP, READ_ONLY_ROLES, STATUSES, TaskPacket, Worker, WorkerEvent, WorkerResult};
