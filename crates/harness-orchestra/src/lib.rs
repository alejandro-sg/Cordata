//! `harness-orchestra`: L2 sans-I/O orchestrator kernel and contracts (harness RFC M6a, M6b, M6c).
//!
//! * [`types`]       `Role`, `StepStatus`, `RunState` (from `harness-protocol`), `Extensions`, `Budget`, `Scope`, ids.
//! * [`worker`]      `Worker`, `TaskPacket`, `WorkerResult`, `WorkerEvent`, `EventSink`.
//! * [`quota`]       `QuotaLedger`, `Unit`, `PoolState`, `EnvelopeState`, `UsageOutcome`, `Allowance`, `Headroom`.
//! * [`record`]      `RunRecord`, `RunConfig`, `ConfigDrift`, `config_drift`, `HandoffStore`, `RunStore` helpers.
//! * [`transport`]   `RunHandle`, `Transport`, `Channel`, `RunControls`, `Isolation`.
//! * [`epoch`]       H-11 monotonic epoch fencing and fenced `RunStore` commits.
//! * [`recovery`]    Per-step recovery state machine, legacy mapping, confirmed escalation, and escalation cap.
//! * [`ensure`]      Ensure-pattern steps, postcondition checks, versioned commits, and crash-resume fast-forward.
//! * [`observer`]    `Observer` trait, `ObserveEvent`, `NoopObserver`, `FanoutObserver`.
//! * [`tape`]        Per-step durable event tape implementing [`Observer`] (`StepTape`, `TapeObserver`).
//! * [`scope`]       Pure step file-scope validation and matching.
//! * [`plan`]        Plan artifact, schema checks, DAG validation, and rendering.
//! * [`handoff`]     Typed, secret-scrubbed step handoff packets.
//! * [`checkpoints`] Checkpoint store trait seam (`Checkpoints`, `Snapshot`, `RestoreReport`).
//! * [`digest`]      Content digest of a project tree (what lets a passed check be skipped).
//! * [`blocking`]    Blocking work off the run's async thread.
//! * [`roster`]      `Candidate`, `Runnable`, `Outcome`, `Roster`, `StaticRoster`.
//! * [`executor`]    Generic DAG/wave `StepExecutor`, `Config`, `ExecResult`, `PeerBus`.
//! * [`kernel`]      Generic durable `Kernel` state-machine runner and `PhasePipeline` trait.

pub mod blocking;
pub mod brief;
pub mod checkpoints;
pub mod digest;
pub mod ensure;
pub mod epoch;
pub mod executor;
pub mod handoff;
pub mod kernel;
pub mod observer;
pub mod plan;
pub mod quota;
pub mod record;
pub mod recovery;
pub mod roster;
pub mod scope;
pub mod tape;
pub mod transport;
pub mod types;
pub mod worker;

pub use checkpoints::{Checkpoints, RestoreReport, Snapshot};
pub use ensure::{
    EnsureError, EnsureOutcome, FastForwardPlan, ensure_async, ensure_recovery_edge, ensure_sync, fast_forward_steps,
    reconcile_crashed_on_resume, sync_plan_step_status,
};
pub use epoch::{EpochError, EpochFence, FencedWriteError, StepLease, fenced_commit_result, fenced_save_run};
pub use executor::{
    ASKS, Config as ExecConfig, Controls as ExecControls, ExecResult, MAX_ATTEMPTS, PeerBus, PromptContextFn, StepCheck,
    StepCheckFilter, StepExecutor, direction_line, form_wave, step_prompt,
};
pub use handoff::{Build as HandoffBuild, HandoffPacket, UnknownReason};
pub use kernel::{EventListener, Kernel, KernelWorld, PhasePipeline, artifacts_dir, exec_controls, start, start_kernel};
pub use observer::{FanoutObserver, NoopObserver, ObserveEvent, Observer};
pub use plan::{Criterion, Options as PlanOptions, Plan, PlanError, Step};
pub use quota::{
    Allowance, EnvelopeState, Headroom, NoopQuota, PoolState, QuotaLedger, SUBSCRIPTION_FAMILIES, Unit, UsageOutcome, bounded_envelope,
    is_subscription,
};
pub use record::{ConfigDrift, HandoffStore, RunConfig, RunRecord, config_drift, load_run, recent_runs, save_run, short_id};
pub use recovery::{
    CONFIRMED_ESCALATION_STREAK, DEFAULT_BLOCKED_WAIT_S, DEFAULT_MAX_ATTEMPTS, DEFAULT_MAX_ESCALATIONS_PER_STEP,
    DEFAULT_MAX_RECOVERIES, DEFAULT_MAX_REPLANS_PER_RUN, LegacyMapping, RecoveryEvent, RecoveryLimits, RecoveryState,
    RunReplanGate, StageObservation, StageScoreTracker, StepRecovery, TransitionError, UnsupportedStepStatus,
    VerifyFailure,
};
pub use roster::{Candidate, Outcome, Roster, Runnable, StaticRoster};
pub use tape::{StepTape, TapeObserver, latest_step_tape, list_step_tapes, read_tape, tape_path, trace_id_for_run};
pub use transport::{
    Channel, ChannelControls, CombinedControls, ControlRequest, Harvest, Isolation, RunControls, RunHandle,
    SandboxHandle, StreamTransport, Transport, TransportError, control_request_of,
};
pub use types::{
    Budget, Extensions, Role, RunEvent, RunEventKind, RunId, RunState, Scope, StepId, StepStatus, TERMINAL, TaskId, UnknownRole, UnknownStepStatus,
    WorkerId,
};
pub use worker::{EventSink, GAVE_UP, READ_ONLY_ROLES, STATUSES, TaskPacket, Worker, WorkerEvent, WorkerResult};
