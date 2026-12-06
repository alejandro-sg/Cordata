//! Host hook JSON. Each host's deny is the object that host actually blocks on.

use serde_json::{Value, json};

use crate::Decision;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Host {
    Claude,
    Agy,
    Grok,
}

/// Allow is `{}` on every host. Deny is Claude's `hookSpecificOutput`, or a top-level `decision` for agy and Grok.
/// Grok's short hooks page fails open on an unrecognized object, so a Claude-only document is not used there.
pub fn hook(host: Host, decision: &Decision) -> Value {
    let Decision::Deny { reason } = decision else {
        return json!({});
    };
    match host {
        Host::Claude => json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }
        }),
        Host::Agy | Host::Grok => json!({"decision": "deny", "reason": reason}),
    }
}
