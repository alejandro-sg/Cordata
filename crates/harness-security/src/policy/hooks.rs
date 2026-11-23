//! Tool lifecycle hooks: the spec (what `hooks.json` says, and the approval that pins a project's file). The registry
//! that runs them, confined or not, is the chat engine's (`acp_core::hooks`); this part is policy (harness RFC M3a).
//!
//! Inspired by the Harness² lifecycle hooks architecture (`harness2/substrate/codex.py`),
//! lifecycle hooks act inside the tool loop and cannot be bypassed or skipped by the model.
//!
//! Hooks can be configured via:
//! - `.cordata/hooks.json` in the workspace root
//! - `~/.cordata/hooks.json` globally
//! - Programmatic configuration on `acp_core::hooks::HooksRegistry`
//!
//! Supported events:
//! - `PreToolUse`: Evaluated before tool execution. Can `Allow` or `Block { reason }`.
//! - `PostToolUse`: Evaluated after tool execution. Can `Allow`, `Block { reason }`, or `Feedback { note }`.

use std::path::Path;
use serde::{Deserialize, Serialize};

/// Decision returned by a lifecycle hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "decision", rename_all = "lowercase")]
pub enum HookDecision {
    #[default]
    Allow,
    Block {
        #[serde(default)]
        reason: String,
    },
    Feedback {
        #[serde(default)]
        reason: String,
    },
}

/// A hook action to execute.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum HookAction {
    /// Execute an external command. Tool call JSON is passed on stdin; exit code and stdout determine decision.
    Command {
        command: String,
        #[serde(default)]
        timeout_secs: Option<u64>,
    },
    /// Built-in native check: verify that test assertions or required checks are not stripped.
    CheckAssertions,
    /// Built-in native check: verify syntax of written files (JSON, TOML, Rust).
    CheckSyntax,
}

/// A rule binding a tool matcher to one or more hook actions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookRule {
    /// Tool name to match, or `"*"` to match all tools.
    #[serde(default = "default_matcher")]
    pub matcher: String,
    #[serde(default)]
    pub hooks: Vec<HookAction>,
}

fn default_matcher() -> String {
    "*".to_string()
}

/// File schema for `.cordata/hooks.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HooksConfig {
    #[serde(default)]
    pub hooks: HooksMap,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HooksMap {
    #[serde(rename = "PreToolUse", default)]
    pub pre_tool_use: Vec<HookRule>,
    #[serde(rename = "PostToolUse", default)]
    pub post_tool_use: Vec<HookRule>,
}

/// The `mcp.approved` entry that lets a project's hooks run: `<folder>|.cordata/hooks.json|sha256:<digest>`. The digest
/// covers the file and every project file its commands name (`./scripts/check.sh`), so editing a called script also
/// needs a new approval.
pub fn project_approval(cwd: &Path, content: &str, config: &HooksConfig) -> String {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let rules = config.hooks.pre_tool_use.iter().chain(&config.hooks.post_tool_use);
    let commands = rules.flat_map(|r| &r.hooks).filter_map(|h| if let HookAction::Command { command, .. } = h { Some(command) } else { None });
    for word in commands.flat_map(|c| c.split_whitespace()).map(|w| w.trim_matches(['\'', '"'])) {
        let path = cwd.join(word);
        // Regular files only (never a FIFO or device), and not huge.
        if std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= 4 * 1024 * 1024)
            && let Ok(bytes) = std::fs::read(&path)
        {
            hasher.update(word.as_bytes());
            hasher.update(Sha256::digest(&bytes));
        }
    }
    let hex: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    let folder = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    format!("{}|.cordata/hooks.json|sha256:{hex}", folder.display())
}

pub fn matches_matcher(matcher: &str, tool_name: &str) -> bool {
    matcher == "*" || matcher.eq_ignore_ascii_case(tool_name)
}

/// The person's own hooks (`$CORDATA_HOME/hooks.json`): every command they name, for `cordata doctor` (H-16). These
/// need no approval and run unconfined, with the person's rights, by design: they are trusted like the person's
/// shell. `None` when there is no such file; `Err` when it does not parse.
pub fn user_hook_commands(home: &Path) -> Option<Result<Vec<String>, String>> {
    let path = home.join("hooks.json");
    let content = std::fs::read_to_string(&path).ok()?;
    Some(serde_json::from_str::<HooksConfig>(&content).map_err(|e| e.to_string()).map(|config| {
        let rules = config.hooks.pre_tool_use.iter().chain(&config.hooks.post_tool_use);
        rules.flat_map(|r| &r.hooks).filter_map(|h| if let HookAction::Command { command, .. } = h { Some(command.clone()) } else { None }).collect()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_hooks_are_listed_for_the_doctor() {
        let dir = tempfile::tempdir().unwrap();
        assert!(user_hook_commands(dir.path()).is_none());
        std::fs::write(dir.path().join("hooks.json"), r#"{"hooks":{"PreToolUse":[{"matcher":"*","hooks":[{"type":"command","command":"~/bin/audit.sh"},{"type":"checkassertions"}]}]}}"#).unwrap();
        assert_eq!(user_hook_commands(dir.path()), Some(Ok(vec!["~/bin/audit.sh".to_owned()])));
        std::fs::write(dir.path().join("hooks.json"), "{").unwrap();
        assert!(matches!(user_hook_commands(dir.path()), Some(Err(_))));
        assert!(matches_matcher("*", "edit_file") && matches_matcher("EDIT_FILE", "edit_file") && !matches_matcher("read_file", "edit_file"));
    }
}
