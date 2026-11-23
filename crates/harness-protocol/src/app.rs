//! Typed control protocol for `cordata-app` (`status`, `ls`, `read`, `do <action>`), carried over the
//! versioned NDJSON stream after [`crate::Hello`] (harness RFC M7).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Window actions invoked by `cordata-app do <action> [arg]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum AppAction {
    New,
    Close,
    Next,
    Prev,
    Switch { slot: usize },
    Attention,
    Prompt { text: String },
    Run { command: String },
    Focus,
}

/// Request sent over `cordata-app.sock` after the `Hello` handshake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum AppCommand {
    Status,
    Ls,
    Read,
    Do {
        #[serde(flatten)]
        action: AppAction,
    },
}

/// Reply returned by the open `cordata-app` window for an [`AppCommand`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(flatten)]
    pub data: Map<String, Value>,
}

impl AppResponse {
    /// Successful reply carrying structured fields from an object `Value` (or empty map if not an object).
    pub fn ok(payload: Value) -> Self {
        let data = match payload {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        Self { ok: true, error: None, data }
    }

    /// Error reply with a human-readable message.
    pub fn err(error: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(error.into()),
            data: Map::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn app_commands_and_responses_round_trip() {
        let cases = [
            AppCommand::Status,
            AppCommand::Ls,
            AppCommand::Read,
            AppCommand::Do { action: AppAction::New },
            AppCommand::Do { action: AppAction::Close },
            AppCommand::Do { action: AppAction::Next },
            AppCommand::Do { action: AppAction::Prev },
            AppCommand::Do { action: AppAction::Switch { slot: 2 } },
            AppCommand::Do { action: AppAction::Attention },
            AppCommand::Do { action: AppAction::Prompt { text: "fix the test".into() } },
            AppCommand::Do { action: AppAction::Run { command: "cargo test".into() } },
            AppCommand::Do { action: AppAction::Focus },
        ];
        for cmd in cases {
            let line = crate::encode_ndjson_line(&cmd).unwrap();
            assert!(line.ends_with('\n') && !line[..line.len() - 1].contains('\n'));
            let back: AppCommand = crate::decode_ndjson_line(&line).unwrap();
            assert_eq!(back, cmd);
        }

        let ok = AppResponse::ok(json!({"threads": 2}));
        let ok_line = crate::encode_ndjson_line(&ok).unwrap();
        let ok_back: AppResponse = crate::decode_ndjson_line(&ok_line).unwrap();
        assert!(ok_back.ok);
        assert_eq!(ok_back.data.get("threads"), Some(&json!(2)));

        let err = AppResponse::err("unknown command");
        let err_line = crate::encode_ndjson_line(&err).unwrap();
        let err_back: AppResponse = crate::decode_ndjson_line(&err_line).unwrap();
        assert!(!err_back.ok);
        assert_eq!(err_back.error.as_deref(), Some("unknown command"));
    }
}
