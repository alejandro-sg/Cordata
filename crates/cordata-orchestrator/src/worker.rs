//! Re-exports the L2 worker contract from `harness-orchestra` (harness RFC M6a).

pub use harness_orchestra::{
    EventSink, Extensions, GAVE_UP, READ_ONLY_ROLES, Role, STATUSES, StepStatus, TaskPacket, UsageOutcome, Worker,
    WorkerEvent, WorkerResult,
};
