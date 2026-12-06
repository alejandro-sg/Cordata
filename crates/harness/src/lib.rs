//! `harness`: the facade over [`harness_core`] and its L3 wiring (providers, tools, MCP, the Seatbelt sandbox). It was
//! the old core shim until harness RFC M8a; every host (`acp-tui`, `cordata-app`, `cordata-run`) consumes `SessionHandle` and
//! `AppEvent` from here. Since M11 it is also the outside world's entry: [`prelude`], the [`Harness`] builder that adds a
//! project's own tools to the built-in agent, and the [`bundles`].

/// The person's rules and the auto judge now live in `harness_security::policy` (harness RFC M3a).
pub use harness_security::policy::{self, auto};
pub mod builder;
pub mod error;
pub mod events;
pub mod history;
pub mod hooks;
pub mod native;
pub mod permission;
pub mod prelude;
pub mod session;

pub use error::{Error, Result};
pub use events::{
    AppEvent, ContextBreakdown, FileDiff, PlanItem, PlanItemStatus, PlanUpdate, Restored, SessionInfo, StopReason,
    TokenUsage, ToolCallInfo, ToolCallPatch, ToolKind, ToolStatus,
};
pub use permission::{ApprovalDecision, PermissionInfo};
pub use policy::Mode;
/// Model round-trips one prompt may take before the turn pauses.
pub use harness_core::MAX_ROUNDS;
pub use builder::{Agent, Harness, Run};
pub use session::{Attachment, ExtraTools, SandboxOverride, SessionHandle, SessionOptions};

/// The bundles (M11): `coding` is the built-in tool set and is always in; `mac` exposes the Seatbelt sandbox, `linux`
/// the bubblewrap pipeline, `remote` the SSH transport and code sync for a box.
pub mod bundles {
    #[cfg(feature = "mac")]
    pub use sandbox_seatbelt as mac;
    #[cfg(feature = "linux")]
    pub use sandbox_linux as linux;
    #[cfg(feature = "remote")]
    pub use remote_ssh as remote;
    pub use harness_tools as coding;
}
