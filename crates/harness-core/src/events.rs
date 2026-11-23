//! `AppEvent`: the one vocabulary front ends consume, produced by the chat engine.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::oneshot;

use crate::permission::{ApprovalDecision, PermissionInfo};
pub use crate::tool::FileDiff;
pub use harness_protocol::TokenUsage;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    Other,
}

impl ToolKind {
    pub fn label(self) -> &'static str {
        match self {
            ToolKind::Read => "read",
            ToolKind::Edit => "edit",
            ToolKind::Delete => "delete",
            ToolKind::Move => "move",
            ToolKind::Search => "search",
            ToolKind::Execute => "execute",
            ToolKind::Think => "think",
            ToolKind::Fetch => "fetch",
            ToolKind::Other => "other",
        }
    }

    /// The policy kind (`harness_protocol::ToolKind`) by the fixed C-2 table of the harness RFC. This enum stays the
    /// display vocabulary (its nine labels); the guard and policy reason about the seven protocol kinds.
    pub fn protocol(self) -> harness_protocol::ToolKind {
        use harness_protocol::ToolKind as P;
        match self {
            ToolKind::Read => P::Read,
            ToolKind::Search => P::Search,
            ToolKind::Edit | ToolKind::Delete | ToolKind::Move => P::Edit,
            ToolKind::Execute => P::Execute,
            // Thinking has no side effect.
            ToolKind::Think => P::Read,
            ToolKind::Fetch => P::Network,
            // Unknown always asks first.
            ToolKind::Other => P::Unknown,
        }
    }

    /// Converts a protocol [`harness_protocol::ToolKind`] into the display vocabulary.
    pub fn from_protocol(kind: harness_protocol::ToolKind) -> Self {
        use harness_protocol::ToolKind as P;
        match kind {
            P::Read => ToolKind::Read,
            P::Search => ToolKind::Search,
            P::Edit => ToolKind::Edit,
            P::Execute => ToolKind::Execute,
            P::Network => ToolKind::Fetch,
            P::Ask | P::Unknown => ToolKind::Other,
        }
    }

    /// Display kind for a tool call, keeping `run_command` in [`ToolKind::Execute`] even when `network: true`.
    pub fn for_tool(name: &str, kind: harness_protocol::ToolKind) -> Self {
        if name == "run_command" && kind == harness_protocol::ToolKind::Network {
            ToolKind::Execute
        } else {
            Self::from_protocol(kind)
        }
    }
}

#[cfg(test)]
mod toolkind_tests {
    use super::ToolKind;
    use harness_protocol::ToolKind as P;

    /// C-2: every one of the nine display kinds maps onto exactly the protocol kind the RFC's table names.
    #[test]
    fn toolkind_mapping() {
        let table = [
            (ToolKind::Read, P::Read),
            (ToolKind::Edit, P::Edit),
            (ToolKind::Delete, P::Edit),
            (ToolKind::Move, P::Edit),
            (ToolKind::Search, P::Search),
            (ToolKind::Execute, P::Execute),
            (ToolKind::Think, P::Read),
            (ToolKind::Fetch, P::Network),
            (ToolKind::Other, P::Unknown),
        ];
        for (old, new) in table {
            assert_eq!(old.protocol(), new, "{}", old.label());
            // An exhaustive match: a tenth display kind fails to compile here until it is added to the table.
            match old {
                ToolKind::Read | ToolKind::Edit | ToolKind::Delete | ToolKind::Move | ToolKind::Search | ToolKind::Execute | ToolKind::Think | ToolKind::Fetch | ToolKind::Other => {}
            }
        }
        assert_eq!(table.len(), 9);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

impl ToolStatus {
    pub fn label(self) -> &'static str {
        match self {
            ToolStatus::Pending => "pending",
            ToolStatus::InProgress => "in_progress",
            ToolStatus::Completed => "completed",
            ToolStatus::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanItemStatus {
    Pending,
    InProgress,
    Completed,
    Cancelled,
}

impl PlanItemStatus {
    pub fn label(self) -> &'static str {
        match self {
            PlanItemStatus::Pending => "pending",
            PlanItemStatus::InProgress => "in_progress",
            PlanItemStatus::Completed => "completed",
            PlanItemStatus::Cancelled => "cancelled",
        }
    }
}

/// One step in a structured plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanItem {
    pub step: String,
    pub status: PlanItemStatus,
}

/// A structured plan update from an agent or orchestrator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanUpdate {
    Items {
        explanation: Option<String>,
        items: Vec<PlanItem>,
    },
    Markdown(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    Cancelled,
    Other(String),
}

impl StopReason {
    pub fn as_str(&self) -> &str {
        match self {
            StopReason::EndTurn => "end_turn",
            StopReason::MaxTokens => "max_tokens",
            StopReason::MaxTurnRequests => "max_turn_requests",
            StopReason::Refusal => "refusal",
            StopReason::Cancelled => "cancelled",
            StopReason::Other(other) => other,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolCallInfo {
    pub id: String,
    pub name: String,
    pub kind: ToolKind,
    pub status: ToolStatus,
    pub raw_input: Option<Value>,
    pub content: String,
    pub diffs: Vec<FileDiff>,
}

/// A tool-call update. `content`, when present, *replaces* what was shown
/// (swarm progress is a cumulative log; results are final).
#[derive(Debug, Clone, Default)]
pub struct ToolCallPatch {
    pub id: String,
    pub status: Option<ToolStatus>,
    pub content: Option<String>,
    /// The call's complete input (the start event carries only what had streamed).
    pub raw_input: Option<Value>,
    /// What an edit will change, sent before it runs.
    pub diffs: Option<Vec<FileDiff>>,
}

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub session_id: String,
    pub cwd: String,
    /// The model answering, e.g. `claude-sonnet-5-5`.
    pub model: String,
    /// What the banner shows after the model: `native · <model>`.
    pub transport: String,
}

/// One entry of a resumed session, for the front end to redraw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Restored {
    User(String),
    Agent(String),
    /// A tool call: its name and a one-line summary of its input.
    Tool { name: String, summary: String },
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, Default)]
pub struct ContextBreakdown {
    pub system_tokens: usize,
    pub skills_tokens: usize,
    pub tools_tokens: usize,
    pub pruned_tools_count: usize,
    pub user_tokens: usize,
    pub assistant_tokens: usize,
    pub tool_results_tokens: usize,
    pub total_estimated_tokens: usize,
}

#[derive(Debug)]
pub enum AppEvent {
    Connected(SessionInfo),
    AgentText(String),
    AgentThought(String),
    ToolCallStarted(ToolCallInfo),
    ToolCallUpdated(ToolCallPatch),
    /// The engine is blocked until `decision` is answered. Dropping the sender counts as a rejection.
    PermissionRequested {
        info: PermissionInfo,
        decision: oneshot::Sender<ApprovalDecision>,
    },
    /// One model request of the turn finished; a turn with tool calls has several.
    Usage(TokenUsage),
    /// The session now answers with another model (`set_model`); the conversation carries on.
    ModelChanged(String),
    /// Context window compaction happened (`G4`).
    Compacted {
        before: usize,
        after: usize,
        summary: String,
    },
    /// Itemized breakdown of prompt context tokens (`G5`).
    Context(ContextBreakdown),
    /// Auto mode allowed tool call `id` without a card (`auto::judge`), for this reason.
    AutoAllowed {
        id: String,
        reason: String,
    },
    /// A structured plan update from the model or orchestrator.
    PlanUpdated(PlanUpdate),
    /// Who answers approvals now (`chat.mode`, or `set_mode`).
    ModeChanged(harness_security::policy::Mode),
    /// The pinned write-scope prefixes for `auto` mode (`set_scope`); empty means whole project.
    ScopeChanged(Vec<String>),
    TurnComplete(StopReason),
    /// The turn failed; the session stays usable.
    TurnFailed(String),
    /// Non-fatal problem, or something the person should know (a rule that allowed a call without asking).
    Notice(String),
    /// A saved session was loaded (`/resume`): the conversation so far, and the id it keeps being saved under.
    SessionRestored { session_id: String, entries: Vec<Restored> },
    /// A resume was refused because that conversation is open in another window or thread; the session carries on as it was.
    ResumeRefused { session_id: String, why: String },
    /// The connection died; no more events follow except `Closed`.
    ConnectionError(String),
    Closed,
}
