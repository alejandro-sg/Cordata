//! `harness-orchestra`: L2 sans-I/O contracts for the multi-worker orchestrator (harness RFC M6a).
//!
//! * [`types`]     `Role`, `StepStatus`, `RunState` (from `harness-protocol`), `Extensions`, `Budget`, `Scope`, ids.
//! * [`worker`]    `Worker`, `TaskPacket`, `WorkerResult`, `WorkerEvent`, `EventSink`.
//! * [`quota`]     `QuotaLedger`, `Unit`, `PoolState`, `EnvelopeState`, `UsageOutcome`, `Allowance`, `Headroom`.
//! * [`record`]    `RunRecord`, `RunConfig`, `ConfigDrift`, `config_drift`, `HandoffStore`, `RunStore` helpers.
//! * [`transport`] `RunHandle`, `Transport`, `Channel`, `RunControls`, `Isolation`.

pub mod quota;
pub mod record;
pub mod transport;
pub mod types;
pub mod worker;

pub use quota::{Allowance, EnvelopeState, Headroom, NoopQuota, PoolState, QuotaLedger, Unit, UsageOutcome};
pub use record::{ConfigDrift, HandoffStore, RunConfig, RunRecord, config_drift, load_run, recent_runs, save_run, short_id};
pub use transport::{Channel, ControlRequest, Harvest, Isolation, RunControls, RunHandle, SandboxHandle, Transport, TransportError};
pub use types::{
    Budget, Extensions, Role, RunEvent, RunEventKind, RunId, RunState, Scope, StepId, StepStatus, TERMINAL, TaskId, UnknownRole, UnknownStepStatus,
    WorkerId,
};
pub use worker::{EventSink, GAVE_UP, READ_ONLY_ROLES, STATUSES, TaskPacket, Worker, WorkerEvent, WorkerResult};
