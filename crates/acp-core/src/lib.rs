//! The agent engine and its session API, with no UI: `acp-tui` and `cordata-app` both consume `SessionHandle` and
//! `AppEvent`, so the engine, its tools and the approval round-trip exist exactly once.

pub mod acp_registry;
/// The person's rules and the auto judge now live in `harness_security::policy` (harness RFC M3a).
pub use harness_security::policy::{self, auto};
pub mod error;
pub mod events;
pub mod history;
pub mod hooks;
pub mod native;
pub mod permission;
pub mod session;
pub mod transport;

pub use error::{Error, Result};
pub use events::{
    AppEvent, ContextBreakdown, FileDiff, PlanItem, PlanItemStatus, PlanUpdate, Restored, SessionInfo, StopReason,
    TokenUsage, ToolCallInfo, ToolCallPatch, ToolKind, ToolStatus,
};
pub use permission::{ApprovalDecision, PermissionInfo};
pub use policy::Mode;
pub use session::{Attachment, SessionHandle, SessionOptions};
pub use transport::BackendTransport;
