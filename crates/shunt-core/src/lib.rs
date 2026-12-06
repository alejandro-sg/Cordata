//! Deny-only policy for a subscription CLI's PreToolUse hook.
//!
//! The crate does no I/O. The caller passes the tool name, the tool input, and any size it already measured.
//! Outline text, when the caller has one, becomes the deny reason. There is no rewrite and no replace.

mod map;
mod shell;

pub use map::{Host, hook};
pub use shell::segments;

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny { reason: String },
}

#[derive(Debug, Clone, Copy)]
pub struct Policy {
    pub max_bytes: usize,
    pub max_lines: usize,
    pub max_tokens: usize,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            max_bytes: 200_000,
            max_lines: 1_200,
            max_tokens: 48_000,
        }
    }
}

/// Sizes the caller measured. `None` means it did not measure, which is not the same as zero.
#[derive(Debug, Clone, Copy, Default)]
pub struct Measurement {
    pub bytes: Option<usize>,
    pub lines: Option<usize>,
}

#[derive(Debug, Clone, Copy)]
pub struct Call<'a> {
    pub tool: &'a str,
    pub input: &'a Value,
    pub measured: Measurement,
    /// Shown to the model on Claude. The other hosts receive it as `reason`; whether they insert it is unverified.
    pub outline: Option<&'a str>,
}

const SECRET_NAMES: &[&str] = &[".env", "id_rsa", "id_ed25519", "credentials.json"];

/// File names that must not be read or written through a subscription tool.
pub fn is_secret(path: &str) -> bool {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    // The plan's deny glob is `.env*`: `.env`, `.env.local`, `.envrc`.
    if SECRET_NAMES.contains(&name) || name.starts_with(".env") {
        return true;
    }
    name.ends_with(".pem") || name.ends_with(".key") || name.ends_with(".pfx")
}

fn is_edit(tool: &str) -> bool {
    matches!(tool, "Write" | "Edit" | "MultiEdit" | "NotebookEdit")
}

const BULK_READ: &[&str] = &["cat", "head", "tail", "less", "more", "bat", "nl"];

fn over_threshold(policy: Policy, measured: Measurement) -> bool {
    measured.bytes.is_some_and(|n| n > policy.max_bytes)
        || measured.lines.is_some_and(|n| n > policy.max_lines)
        || measured.bytes.is_some_and(|n| n / 4 > policy.max_tokens)
}

fn string_field<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| input.get(*key).and_then(Value::as_str))
}

fn command_of(input: &Value) -> Option<&str> {
    string_field(input, &["command", "cmd"])
}

fn paths_of(tool: &str, input: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    if let Some(path) = string_field(input, &["file_path", "path", "notebook_path", "pattern"]) {
        paths.push(path.to_owned());
    }
    if tool == "Bash"
        && let Some(command) = command_of(input)
    {
        for segment in segments(command) {
            if !shell::argv0(&segment).is_some_and(|name| BULK_READ.contains(&name)) {
                continue;
            }
            for token in shell::tokens(&segment).into_iter().skip(1) {
                paths.push(token.to_owned());
            }
        }
    }
    paths
}

fn bash_reads(input: &Value) -> bool {
    let Some(command) = command_of(input) else {
        return false;
    };
    segments(command)
        .iter()
        .any(|segment| shell::argv0(segment).is_some_and(|name| BULK_READ.contains(&name)))
}

fn deny(outline: Option<&str>, fallback: &str) -> Decision {
    let reason = outline.filter(|s| !s.is_empty()).unwrap_or(fallback);
    Decision::Deny {
        reason: reason.to_owned(),
    }
}

pub fn decide(policy: Policy, call: Call<'_>) -> Decision {
    if paths_of(call.tool, call.input)
        .iter()
        .any(|path| is_secret(path))
    {
        return deny(call.outline, "denied: credential path");
    }
    let sized = call.tool == "Read"
        || call.tool == "Grep"
        || call.tool == "Glob"
        || (call.tool == "Bash" && bash_reads(call.input));
    if sized && !is_edit(call.tool) && over_threshold(policy, call.measured) {
        return deny(call.outline, "denied: read exceeds the shunt threshold");
    }
    Decision::Allow
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call<'a>(
        tool: &'a str,
        input: &'a Value,
        measured: Measurement,
        outline: Option<&'a str>,
    ) -> Call<'a> {
        Call {
            tool,
            input,
            measured,
            outline,
        }
    }

    #[test]
    fn secrets_are_denied_and_edits_of_ordinary_files_are_not() {
        let policy = Policy {
            max_bytes: 10,
            max_lines: 2,
            max_tokens: 2,
        };
        let big = Measurement {
            bytes: Some(100),
            lines: Some(20),
        };
        let env = json!({"file_path": "config/.env"});
        assert!(matches!(
            decide(policy, call("Read", &env, Measurement::default(), None)),
            Decision::Deny { .. }
        ));
        let edit = json!({"file_path": "src/a.rs"});
        assert_eq!(
            decide(policy, call("Edit", &edit, big, None)),
            Decision::Allow
        );
        assert!(is_secret("app/.envrc"));
        assert!(!is_secret("src/environment.rs"));
        let write_env = json!({"file_path": ".env.local"});
        assert!(matches!(
            decide(
                policy,
                call("Write", &write_env, Measurement::default(), None)
            ),
            Decision::Deny { .. }
        ));
    }

    #[test]
    fn a_large_read_uses_the_outline_and_a_small_one_is_allowed() {
        let policy = Policy::default();
        let file = json!({"file_path": "src/lib.rs"});
        let big = Measurement {
            bytes: Some(policy.max_bytes + 1),
            lines: None,
        };
        let decision = decide(policy, call("Read", &file, big, Some("file has 3 symbols")));
        assert_eq!(
            decision,
            Decision::Deny {
                reason: "file has 3 symbols".into()
            }
        );
        assert_eq!(
            decide(
                policy,
                call(
                    "Read",
                    &file,
                    Measurement {
                        bytes: Some(10),
                        lines: Some(1)
                    },
                    None
                )
            ),
            Decision::Allow
        );
        let unnamed = decide(policy, call("Read", &file, big, None));
        assert_eq!(
            unnamed,
            Decision::Deny {
                reason: "denied: read exceeds the shunt threshold".into()
            }
        );
    }

    #[test]
    fn compound_bash_is_walked_and_quotes_hide_separators() {
        let policy = Policy {
            max_bytes: 10,
            max_lines: 2,
            max_tokens: 2,
        };
        let big = Measurement {
            bytes: Some(100),
            lines: None,
        };
        let dumped = json!({"command": "echo ok && cat src/lib.rs"});
        assert!(matches!(
            decide(policy, call("Bash", &dumped, big, None)),
            Decision::Deny { .. }
        ));
        let quoted = json!({"command": "echo \"cat .env\""});
        assert_eq!(
            decide(policy, call("Bash", &quoted, big, None)),
            Decision::Allow
        );
        let secret = json!({"command": "head secrets.pem | wc -l"});
        assert!(
            matches!(decide(policy, call("Bash", &secret, Measurement::default(), None)), Decision::Deny { reason } if reason == "denied: credential path")
        );
        assert_eq!(
            segments("echo \"&& cat .env\""),
            vec!["echo && cat .env".to_owned()]
        );
    }

    #[test]
    fn the_three_hosts_do_not_share_one_deny_document() {
        let decision = Decision::Deny {
            reason: "outline".into(),
        };
        let claude = hook(Host::Claude, &decision);
        assert_eq!(claude["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(
            claude["hookSpecificOutput"]["permissionDecisionReason"],
            "outline"
        );
        assert!(claude.get("decision").is_none());
        for host in [Host::Agy, Host::Grok] {
            let doc = hook(host, &decision);
            assert_eq!(doc["decision"], "deny");
            assert_eq!(doc["reason"], "outline");
            assert!(doc.get("hookSpecificOutput").is_none());
        }
        assert_eq!(hook(Host::Grok, &Decision::Allow), json!({}));
    }
}
