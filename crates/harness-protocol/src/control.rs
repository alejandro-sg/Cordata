//! What a front end may ask a run to do: one JSON line per request in `<run>/control.ndjson`. Both the writers
//! (`cordata pause|cancel|resume`, the window) and the reader (the runner's `FileControls`) use these types, so a field
//! one side spells differently is refused instead of ignored (B1).

use serde::{Deserialize, Serialize};

/// A person's answer to a permission ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Deny,
}

/// One request. Fields a writer leaves out take their defaults; `by` names who asked (shown in the run's history).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ControlCommand {
    /// Stop at the next safe point. `now` also asks to stop the worker call in flight (honoured at the next safe point).
    Pause {
        #[serde(default, deserialize_with = "lenient")]
        now: bool,
        #[serde(default, deserialize_with = "lenient")]
        restore: bool,
        #[serde(default, deserialize_with = "lenient")]
        by: String,
    },
    /// End the run; `restore` also puts the project back to the plan-start checkpoint.
    Cancel {
        #[serde(default, deserialize_with = "lenient")]
        now: bool,
        #[serde(default, deserialize_with = "lenient")]
        restore: bool,
        #[serde(default, deserialize_with = "lenient")]
        by: String,
    },
    /// Words for the worker on a step, delivered with its next turn.
    Say {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, deserialize_with = "lenient")]
        by: String,
    },
    /// Stop the worker on a step and hand it the text as a new direction.
    Interrupt {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, deserialize_with = "lenient")]
        by: String,
    },
    /// The person's answer to the question a parked step asked (any parked step when `step` is left out).
    Answer {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<String>,
        text: String,
        #[serde(default, deserialize_with = "lenient")]
        by: String,
    },
    /// A permission decision for a blocked step. Typed, so it can no longer be misspelled; the runner does not act on
    /// it yet (it never did: B1), and nothing in the window sends it until that path exists.
    Permission {
        step: String,
        decision: Decision,
        #[serde(default, deserialize_with = "lenient")]
        by: String,
    },
}

/// Optional fields a hand-written line may carry as `null` or the wrong type: they take their default, as the untyped
/// reader always gave them, instead of refusing the line.
fn lenient<'de, D: serde::Deserializer<'de>, T: Deserialize<'de> + Default>(deserializer: D) -> Result<T, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(T::deserialize(value).unwrap_or_default())
}

impl ControlCommand {
    /// The `cmd` string, as the orchestrator's `ControlRequest.kind` carries it.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Pause { .. } => "pause",
            Self::Cancel { .. } => "cancel",
            Self::Say { .. } => "say",
            Self::Interrupt { .. } => "interrupt",
            Self::Answer { .. } => "answer",
            Self::Permission { .. } => "permission",
        }
    }
}

/// A request as written to the file: the command and when it was written (unix seconds).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlLine {
    #[serde(flatten)]
    pub command: ControlCommand,
    #[serde(default, deserialize_with = "lenient")]
    pub at: f64,
}

impl ControlLine {
    /// The line without its newline.
    pub fn to_line(&self) -> String {
        serde_json::to_string(self).expect("a control line serializes")
    }

    /// One line read back; `None` for a line that is not a known, well-formed request.
    pub fn parse(line: &[u8]) -> Option<Self> {
        serde_json::from_slice(line).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_keep_the_shape_the_runner_has_always_read() {
        let pause = ControlLine { command: ControlCommand::Pause { now: false, restore: false, by: "window".into() }, at: 1.5 };
        assert_eq!(pause.to_line(), r#"{"cmd":"pause","now":false,"restore":false,"by":"window","at":1.5}"#);
        let answer = ControlLine { command: ControlCommand::Answer { step: Some("s1".into()), text: "use sqlite".into(), by: "me".into() }, at: 2.0 };
        assert_eq!(answer.to_line(), r#"{"cmd":"answer","step":"s1","text":"use sqlite","by":"me","at":2.0}"#);
        // Older writers left fields out.
        assert_eq!(ControlLine::parse(br#"{"cmd":"pause","by":"test"}"#).unwrap().command, ControlCommand::Pause { now: false, restore: false, by: "test".into() });
    }

    #[test]
    fn a_misspelled_or_unknown_request_is_refused() {
        // B1: the window used to write `allow`, which nothing could read; a permission must carry a typed decision.
        assert!(ControlLine::parse(br#"{"cmd":"permission","step":"s1","allow":true}"#).is_none());
        assert!(ControlLine::parse(br#"{"cmd":"permission","step":"s1","allowed":true}"#).is_none());
        let ok = ControlLine::parse(br#"{"cmd":"permission","step":"s1","decision":"allow"}"#).unwrap();
        assert_eq!(ok.command, ControlCommand::Permission { step: "s1".into(), decision: Decision::Allow, by: String::new() });
        assert!(ControlLine::parse(br#"{"cmd":"reboot"}"#).is_none());
        assert!(ControlLine::parse(br#"{"cmd":"answer","step":"s1"}"#).is_none(), "an answer needs its text");
        assert!(ControlLine::parse(b"garbage").is_none());
        // Hand-written lines with a null or mistyped optional field still count, as they always did.
        let loose = ControlLine::parse(br#"{"cmd":"cancel","by":null,"restore":"yes","at":"now"}"#).unwrap();
        assert_eq!(loose.command, ControlCommand::Cancel { now: false, restore: false, by: String::new() });
        assert_eq!(ControlLine::parse(br#"{"cmd":"say"}"#).unwrap().command, ControlCommand::Say { step: None, text: None, by: String::new() });
    }
}
