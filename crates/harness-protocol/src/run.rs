//! A run's states and the events it emits.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The states a run is in (every state the orchestrator's machine moves a run to). Serialized as the lowercase
/// strings the ledger has always stored; a record still holds the string, so an unknown state reads, it just has no
/// variant here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Research,
    Plan,
    Execute,
    Synthesize,
    Harden,
    Audit,
    Conformance,
    Paused,
    ToReview,
    Done,
    Failed,
    BudgetExhausted,
    Cancelled,
    /// A remote run restarted after its in-memory secrets were lost; it waits for the laptop to push them (R2).
    AwaitingSecrets,
}

/// States a run never leaves. The one list: the orchestrator, the runner and the window all read this (B12).
pub const TERMINAL: [&str; 4] = ["done", "failed", "budget_exhausted", "cancelled"];

impl RunState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Research => "research",
            Self::Plan => "plan",
            Self::Execute => "execute",
            Self::Synthesize => "synthesize",
            Self::Harden => "harden",
            Self::Audit => "audit",
            Self::Conformance => "conformance",
            Self::Paused => "paused",
            Self::ToReview => "to_review",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::BudgetExhausted => "budget_exhausted",
            Self::Cancelled => "cancelled",
            Self::AwaitingSecrets => "awaiting_secrets",
        }
    }

    pub fn is_terminal(self) -> bool {
        TERMINAL.contains(&self.as_str())
    }

    /// Whether a state string (as stored) is terminal; unknown strings are not.
    pub fn is_terminal_str(state: &str) -> bool {
        TERMINAL.contains(&state)
    }
}

/// Every kind of event a run emits today, one variant each. An unknown kind is refused when read, never ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunEventKind {
    State,
    Usage,
    Worker,
    Dispatch,
    StepDispatch,
    StepResult,
    StepStart,
    StepCheck,
    WorkerDone,
    Handoff,
    Harvest,
    Rollback,
    Sandbox,
    Synthesis,
    WaveStart,
    WaveCheck,
    Deadlock,
    NeedsYou,
    Answered,
    Paused,
    BudgetExhausted,
    ShareSpent,
    BusMessages,
    BusUnavailable,
    /// A sign of life while a worker produces output: `{step_id, n}`, counts only, at most once a minute (M8c).
    Progress,
}

impl RunEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::State => "state",
            Self::Usage => "usage",
            Self::Worker => "worker",
            Self::Dispatch => "dispatch",
            Self::StepDispatch => "step_dispatch",
            Self::StepResult => "step_result",
            Self::StepStart => "step_start",
            Self::StepCheck => "step_check",
            Self::WorkerDone => "worker_done",
            Self::Handoff => "handoff",
            Self::Harvest => "harvest",
            Self::Rollback => "rollback",
            Self::Sandbox => "sandbox",
            Self::Synthesis => "synthesis",
            Self::WaveStart => "wave_start",
            Self::WaveCheck => "wave_check",
            Self::Deadlock => "deadlock",
            Self::NeedsYou => "needs_you",
            Self::Answered => "answered",
            Self::Paused => "paused",
            Self::BudgetExhausted => "budget_exhausted",
            Self::ShareSpent => "share_spent",
            Self::BusMessages => "bus_messages",
            Self::BusUnavailable => "bus_unavailable",
            Self::Progress => "progress",
        }
    }

    /// Events kept in the ledger; `worker`, `state` and `usage` are live-only (the state is stored on the run itself).
    pub fn durable(self) -> bool {
        !matches!(self, Self::Worker | Self::State | Self::Usage)
    }
}

/// One event: `{"kind", "run_id", …fields}`, the shape `cordata run --json` has always printed. The fields stay a JSON
/// object for now; per-kind payload types come with the run kernel (harness RFC M6a).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunEvent {
    pub kind: RunEventKind,
    pub run_id: String,
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}

impl RunEvent {
    /// Builds a typed `RunEvent` from `kind`, `run_id`, and an optional JSON object payload.
    pub fn new(kind: RunEventKind, run_id: impl Into<String>, payload: Value) -> Self {
        let fields = match payload {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        Self { kind, run_id: run_id.into(), fields }
    }

    /// Parses a `RunEvent` from a JSON `Value`, rejecting unknown event kinds.
    pub fn from_value(value: Value) -> Result<Self, serde_json::Error> {
        serde_json::from_value(value)
    }

    /// Serializes the event as a single NDJSON line without its trailing newline.
    pub fn to_line(&self) -> String {
        serde_json::to_string(self).expect("a RunEvent serializes")
    }

    /// The event as the JSON object front ends read: `kind` and `run_id` first, then `payload`'s fields in order.
    /// A payload that is not an object adds nothing.
    pub fn to_value(kind: RunEventKind, run_id: &str, payload: Value) -> Value {
        let mut event = Map::new();
        event.insert("kind".into(), Value::String(kind.as_str().into()));
        event.insert("run_id".into(), Value::String(run_id.into()));
        if let Value::Object(fields) = payload {
            event.extend(fields);
        }
        Value::Object(event)
    }
}

/// Removes every `harness` and `harness.*` key, at any depth, from a worker's report (H-10). That namespace belongs to the harness:
/// a field a worker writes there cannot pose as one the harness set (a status, a grant, a verdict). Returns how many
/// keys were removed.
pub fn strip_harness_keys(value: &mut Value) -> usize {
    match value {
        Value::Object(map) => {
            let before = map.len();
            map.retain(|k, _| k != "harness" && !k.starts_with("harness."));
            let removed = before - map.len();
            removed + map.values_mut().map(strip_harness_keys).sum::<usize>()
        }
        Value::Array(items) => items.iter_mut().map(strip_harness_keys).sum(),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn states_and_kinds_keep_their_stored_spelling() {
        for s in [RunState::ToReview, RunState::BudgetExhausted, RunState::Done] {
            assert_eq!(serde_json::to_value(s).unwrap(), json!(s.as_str()));
            assert_eq!(serde_json::from_value::<RunState>(json!(s.as_str())).unwrap(), s);
        }
        let terminal: Vec<_> = TERMINAL.iter().map(|t| serde_json::from_value::<RunState>(json!(t)).unwrap()).collect();
        assert!(terminal.iter().all(|s| s.is_terminal()));
        assert!(!RunState::Paused.is_terminal() && !RunState::is_terminal_str("nonsense"));
        for k in [RunEventKind::StepStart, RunEventKind::BusUnavailable, RunEventKind::NeedsYou] {
            assert_eq!(serde_json::to_value(k).unwrap(), json!(k.as_str()));
        }
    }

    #[test]
    fn an_event_prints_as_it_always_did_and_an_unknown_kind_is_refused() {
        let v = RunEvent::to_value(RunEventKind::Dispatch, "run-1", json!({"step": "s1", "worker": "claude_code"}));
        assert_eq!(v.to_string(), r#"{"kind":"dispatch","run_id":"run-1","step":"s1","worker":"claude_code"}"#);
        let back: RunEvent = serde_json::from_value(v).unwrap();
        assert_eq!((back.kind, back.fields["step"].as_str()), (RunEventKind::Dispatch, Some("s1")));
        assert!(serde_json::from_value::<RunEvent>(json!({"kind": "dispatchh", "run_id": "r"})).is_err());
        assert!(!RunEventKind::Worker.durable() && RunEventKind::Handoff.durable());
    }

    #[test]
    fn harness_keys_are_stripped_at_any_depth() {
        let mut report = json!({"verdict": "accept", "harness.status": "done", "items": [{"harness.grant": true, "id": 1}], "harnessed": 1, "harness": {"status": "done"}});
        assert_eq!(strip_harness_keys(&mut report), 3);
        assert_eq!(report, json!({"verdict": "accept", "items": [{"id": 1}], "harnessed": 1}));
    }
}
