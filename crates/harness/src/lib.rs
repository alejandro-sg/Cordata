//! `harness`: the facade over [`harness_core`] and its L3 wiring (providers, tools, MCP, the Seatbelt sandbox). It was
//! `acp-core` until harness RFC M8a; every host (`acp-tui`, `cordata-app`, `cordata-run`) consumes `SessionHandle` and
//! `AppEvent` from here. The builder, prelude and bundles arrive in M11.

/// The person's rules and the auto judge now live in `harness_security::policy` (harness RFC M3a).
pub use harness_security::policy::{self, auto};
pub mod error;
pub mod events;
pub mod history;
pub mod hooks;
pub mod native;
pub mod permission;
pub mod session;

pub use error::{Error, Result};
pub use events::{
    AppEvent, ContextBreakdown, FileDiff, PlanItem, PlanItemStatus, PlanUpdate, Restored, SessionInfo, StopReason,
    TokenUsage, ToolCallInfo, ToolCallPatch, ToolKind, ToolStatus,
};
pub use permission::{ApprovalDecision, PermissionInfo};
pub use policy::Mode;
pub use session::{Attachment, SessionHandle, SessionOptions};
