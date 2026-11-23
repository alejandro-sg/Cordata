//! Conversation messages, multimodal parts, tool calls, and token usage (L0).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What one model request cost. `input` is the whole prompt (cached part included): it is how full the context is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input: u64,
    pub output: u64,
    /// The part of `input` read from the provider's prompt cache.
    pub cached: u64,
}

/// Protocol alias for [`TokenUsage`].
pub type Usage = TokenUsage;

/// A tool call the model asked for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub id: String,
    pub name: String,
    pub args: Value,
    /// The provider's opaque reasoning signatures, sent back with the call: Gemini refuses a tool round whose calls
    /// lost them. Only valid for the model that made them, so they are not saved with the session.
    #[serde(skip)]
    pub thought_signatures: Option<Vec<String>>,
}

/// One content part of a conversation message (text, inline image, tool call, or tool result).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Part {
    Text { text: String },
    Image { mime: String, data_base64: String },
    ToolCall { call: Call },
    ToolResult { id: String, output: String },
}

/// One entry of the conversation handed to the provider (and kept on disk in session history).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Msg {
    User { text: String },
    Assistant { text: String, calls: Vec<Call> },
    ToolResult { id: String, output: String },
}

impl Msg {
    /// Expands this message into its [`Part`]s.
    pub fn parts(&self) -> Vec<Part> {
        match self {
            Self::User { text } => vec![Part::Text { text: text.clone() }],
            Self::Assistant { text, calls } => {
                let mut out = Vec::new();
                if !text.is_empty() {
                    out.push(Part::Text { text: text.clone() });
                }
                out.extend(calls.iter().cloned().map(|call| Part::ToolCall { call }));
                out
            }
            Self::ToolResult { id, output } => {
                vec![Part::ToolResult { id: id.clone(), output: output.clone() }]
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn msg_and_part_round_trip_and_skip_thought_signatures() {
        let call = Call {
            id: "c1".into(),
            name: "read_file".into(),
            args: json!({"path": "src/lib.rs"}),
            thought_signatures: Some(vec!["sig".into()]),
        };
        let msg = Msg::Assistant { text: "reading".into(), calls: vec![call.clone()] };
        let encoded = serde_json::to_value(&msg).unwrap();
        assert_eq!(encoded["role"], "assistant");
        assert!(encoded["calls"][0].get("thought_signatures").is_none());

        let decoded: Msg = serde_json::from_value(encoded).unwrap();
        assert_eq!(
            decoded,
            Msg::Assistant {
                text: "reading".into(),
                calls: vec![Call { thought_signatures: None, ..call.clone() }],
            }
        );

        let parts = msg.parts();
        assert_eq!(parts, vec![Part::Text { text: "reading".into() }, Part::ToolCall { call }]);

        let img = Part::Image { mime: "image/png".into(), data_base64: "AAAA".into() };
        let img_json = serde_json::to_value(&img).unwrap();
        assert_eq!(img_json["kind"], "image");
        assert_eq!(serde_json::from_value::<Part>(img_json).unwrap(), img);

        let usage = TokenUsage { input: 100, output: 20, cached: 50 };
        let usage_json = serde_json::to_value(usage).unwrap();
        assert_eq!(serde_json::from_value::<Usage>(usage_json).unwrap(), usage);
    }
}
