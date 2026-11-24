//! What a run-bus post may be (harness RFC M8c). One enum, so the bus, the orchestrator and the board agree on the
//! spelling; an unknown kind is refused when read, as for [`crate::RunEventKind`].

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostKind {
    /// What a step was told: Task, Guardrails, Definition of Done. Built by the orchestrator from plan fields; a
    /// worker can never post it.
    Brief,
    Note,
    Question,
    Answer,
    Finding,
    /// One way, to the person: the worker needs a decision.
    Blocked,
    /// One way, to the person: the worker says it is done. Never marks a step done (only `step_result` and checks do).
    #[serde(rename = "worker_done")]
    Done,
}

impl PostKind {
    pub const ALL: [PostKind; 7] = [Self::Brief, Self::Note, Self::Question, Self::Answer, Self::Finding, Self::Blocked, Self::Done];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Brief => "brief",
            Self::Note => "note",
            Self::Question => "question",
            Self::Answer => "answer",
            Self::Finding => "finding",
            Self::Blocked => "blocked",
            Self::Done => "worker_done",
        }
    }

    /// The stored spelling back to a kind; `None` for anything else (refused, never guessed).
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == text)
    }

    /// Everything but the brief, which only the orchestrator posts.
    pub fn worker_may_post(self) -> bool {
        self != Self::Brief
    }

    /// Kinds that go one way, to the orchestrator and the person; no peer reads them.
    pub fn is_return(self) -> bool {
        matches!(self, Self::Blocked | Self::Done)
    }

    /// Kinds that may name one step they are for (`to`): a filter on reads, never a doorbell.
    pub fn may_address(self) -> bool {
        matches!(self, Self::Question | Self::Answer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_keep_their_spelling_and_unknown_ones_are_refused() {
        for k in PostKind::ALL {
            assert_eq!(serde_json::to_value(k).unwrap(), serde_json::json!(k.as_str()));
            assert_eq!(PostKind::parse(k.as_str()), Some(k));
        }
        assert_eq!(PostKind::parse("done"), None, "the wire spelling is worker_done");
        assert!(serde_json::from_value::<PostKind>(serde_json::json!("doorbell")).is_err());
        assert!(!PostKind::Brief.worker_may_post() && PostKind::Note.worker_may_post());
        assert!(PostKind::Blocked.is_return() && PostKind::Question.may_address() && !PostKind::Note.may_address());
    }
}
