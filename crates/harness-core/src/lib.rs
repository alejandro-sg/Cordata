//! `harness-core`: L2 sans-I/O chat engine, `Provider` and `Tool` contracts, permission gate, and session history
//! (harness RFC M4c).

pub mod brand;
pub mod compact;
pub mod engine;
pub mod error;
pub mod events;
pub mod history;
pub mod hooks;
pub mod permission;
pub mod provider;
pub mod tool;

pub use brand::{MAX_INSTRUCTION_CHARS, brand_doc_stem, brand_slug, default_system_prompt, project_instructions};
pub use engine::{Attachment, Command, Commands, Events, MAX_ROUNDS, Setup, drive, with_attachments};
pub use error::{Error, Result};
pub use events::{
    AppEvent, ContextBreakdown, ContextMetrics, PlanItem, PlanItemStatus, PlanUpdate, Restored, SessionInfo, StopReason,
    TokenUsage, ToolCallInfo, ToolCallPatch, ToolKind, ToolStatus,
};
pub use harness_context::{OffloadOutcome, OffloadStore, window_for_model};
pub use hooks::{HookDecision, Hooks, NoopHooks};
pub use permission::{ApprovalDecision, PermissionInfo};
pub use provider::{Delta, Provider, ProviderError, ToolSpec, is_context_overflow_text};
pub use tool::{
    FileDiff, OFFLOAD_CHARS, OUTLINE_LINES, ProtocolToolKind, Tool, ToolCx, ToolOutput, ToolPlan, ToolRegistry,
    format_sandbox_result, limit_output, offload_dir_for, offload_dir_in, run_tool,
};
