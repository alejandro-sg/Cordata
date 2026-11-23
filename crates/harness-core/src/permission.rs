//! What the engine asks the person, what the person answers, and the permission-gate mapping.

use harness_security::policy::{self, auto};
use serde_json::Value;

use crate::events::ToolKind;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecision {
    Allow,
    /// Allow, and stop asking for this tool for the rest of the session.
    AllowAlways,
    Reject,
    /// Refuse, in the person's own words: the text goes back to the agent as the reason.
    Say(String),
}

#[derive(Debug, Clone)]
pub struct PermissionInfo {
    pub tool_call_id: String,
    pub tool_name: String,
    pub title: String,
    pub kind: ToolKind,
    pub raw_input: Option<Value>,
    /// "Always allow <tool> this session", when the person may offer it.
    pub always_label: Option<String>,
    /// Why auto mode left this call to the person (`auto::judge`); `None` in ask mode.
    pub reason: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Allow { always: bool },
    /// Refused; the text goes back to the model as the tool result.
    Deny(String),
}

/// What "always allow" remembers: the tool, scoped to the concrete binary for a clean offline command (`run_command (cargo)`),
/// and distinct keys for network, destructive, or compound commands so blanket `run_command` is never granted.
pub(crate) fn always_key(name: &str, args: &Value) -> String {
    if name == "run_command" {
        if policy::wants_network(args) {
            "run_command with network access".into()
        } else if auto::command_risk(args).is_some() {
            "run_command (destructive)".into()
        } else if let Some(prog) = auto::command_program(args) {
            format!("run_command ({prog})")
        } else {
            "run_command (unscoped)".into()
        }
    } else {
        name.to_owned()
    }
}

pub(crate) fn request(id: &str, name: &str, kind: ToolKind, args: &Value) -> PermissionInfo {
    let online = name == "run_command" && policy::wants_network(args);
    let cmd_scoped = name != "run_command"
        || (!online && auto::command_risk(args).is_none() && auto::command_program(args).is_some());
    let what = always_key(name, args);
    let title_what = if online { "run_command with network access" } else { name };
    PermissionInfo {
        tool_call_id: id.to_owned(),
        tool_name: name.to_owned(),
        title: format!("Run {title_what}"),
        kind,
        raw_input: Some(args.clone()),
        always_label: cmd_scoped.then(|| format!("Always allow {what} this session")),
        reason: None,
    }
}

pub(crate) fn interpret_call(decision: ApprovalDecision) -> Verdict {
    match decision {
        ApprovalDecision::Allow => Verdict::Allow { always: false },
        ApprovalDecision::AllowAlways => Verdict::Allow { always: true },
        ApprovalDecision::Reject => Verdict::Deny("the user rejected this tool call".into()),
        ApprovalDecision::Say(reason) => Verdict::Deny(format!("the user rejected this tool call: {reason}")),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_card_names_the_tool_and_offers_always_allow() {
        let info = request("c1", "run_command", ToolKind::Execute, &json!({"cmd":"ls"}));
        assert_eq!(info.tool_name, "run_command");
        assert_eq!(info.kind, ToolKind::Execute);
        assert!(info.always_label.as_deref().is_some_and(|l| l.contains("run_command")));
        let online = request("c2", "run_command", ToolKind::Execute, &json!({"cmd":"cargo fetch","network":true}));
        assert_eq!(online.title, "Run run_command with network access");
        assert!(online.always_label.is_none(), "network access is never allowed for the session");
        assert_ne!(always_key("run_command", &json!({"network":true})), always_key("run_command", &json!({})));
    }

    #[test]
    fn decisions_map_to_verdicts() {
        assert_eq!(interpret_call(ApprovalDecision::Allow), Verdict::Allow { always: false });
        assert_eq!(interpret_call(ApprovalDecision::AllowAlways), Verdict::Allow { always: true });
        assert!(matches!(interpret_call(ApprovalDecision::Reject), Verdict::Deny(_)));
        assert!(matches!(interpret_call(ApprovalDecision::Say("no".into())), Verdict::Deny(m) if m.ends_with(": no")));
    }

    #[test]
    fn offline_commands_scope_always_to_the_program_and_refuse_destructive_always() {
        let cargo = request("c1", "run_command", ToolKind::Execute, &json!({"cmd": "cargo test --lib"}));
        let python = request("c2", "run_command", ToolKind::Execute, &json!({"cmd": "python3 script.py"}));
        assert_eq!(cargo.always_label.as_deref(), Some("Always allow run_command (cargo) this session"));
        assert_ne!(always_key("run_command", &json!({"cmd": "cargo test"})), always_key("run_command", &json!({"cmd": "python3 script.py"})));
        assert!(python.always_label.as_deref().is_some_and(|l| l.contains("(python3)")));

        let destructive = request("c3", "run_command", ToolKind::Execute, &json!({"cmd": "git reset --hard HEAD"}));
        assert!(destructive.always_label.is_none(), "destructive commands never offer session-wide always");

        let compound = request("c4", "run_command", ToolKind::Execute, &json!({"cmd": "ls | head"}));
        assert!(compound.always_label.is_none(), "compound/piped commands never offer blanket always");
    }
}
