//! Thin re-export and L3 wiring shim over [`harness_core`] (harness RFC M4c).
//!
//! `acp-tui`, `cordata-app`, and `cordata-run`'s native worker continue consuming `SessionHandle` and `AppEvent`
//! from here while the remaining hosts migrate in M8a.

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
