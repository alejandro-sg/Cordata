//! The pre-tool guard (moved from cordata-guard, harness RFC M3a). [`check_call`] is what the engine runs on every
//! tool call, typed `(ToolKind, input)`: MCP and other unknown tools are covered and ask first (H-04, H-05, B5).
//! [`check`] is the older text interface (no caller in this repository now; kept for hook scripts). Reads `{"tool": "...", "input": {...}}` for the engine's `edit_file` and `run_command`; a returned message means "block" (the binary
//! exits 2 and the message goes back to the model).

use std::path::Path;
use std::sync::LazyLock;

use harness_protocol::ToolKind;
use regex::Regex;
use serde_json::Value;

const SECRET_TEMPLATES: &[&str] = &["example", "sample", "template", "dist"];

/// `.env`, `.env.local`, … but not committed templates (`.env.example`, `.env.sample`, `.env.template`, `.env.dist`).
pub fn is_secret_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return false };
    if name == ".env" {
        return true;
    }
    match name.strip_prefix(".env.") {
        Some(suffix) => !SECRET_TEMPLATES.contains(&suffix),
        None => false,
    }
}

static ENV_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(^|/)(\.env|\.env\..+)$").expect("env path"));
static GIT_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(^|/)\.git(/|$)").expect("git path"));
static ENV_REDIRECT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r">+\s*(\./)?(\w+/)*\.env\b").expect("redirect"));

/// A recursive `rm` of `/`, `~`, `$HOME`, `..` (or only `..` steps) or a top-level folder, however it is spelled:
/// `rm -rf ~/`, `rm -r -f /`, `rm -rf /*`, `rm --recursive --force "$HOME"`, `sudo rm -rf ../`. Both readings of the
/// command are checked, as the auto judge does: split at every operator and quote, and quote-aware words.
fn wipes_a_root(command: &str) -> bool {
    use crate::policy::auto::{Tok, strip_wrappers, tokenize};
    let mut segments: Vec<Vec<String>> = crate::policy::simple_commands(command).iter().map(|s| s.split_whitespace().map(str::to_owned).collect()).collect();
    if let Ok(tokens) = tokenize(command) {
        let mut current = Vec::new();
        for tok in tokens.into_iter().chain(std::iter::once(Tok::Op(";".into()))) {
            match tok {
                Tok::Word(w) => current.push(w),
                Tok::Op(_) => segments.push(strip_wrappers(std::mem::take(&mut current))),
            }
        }
    }
    segments.iter().any(|words| recursive_rm_of_a_root(words))
}

fn recursive_rm_of_a_root(words: &[String]) -> bool {
    let Some((first, rest)) = words.split_first() else { return false };
    if !first.rsplit('/').next().unwrap_or(first).eq_ignore_ascii_case("rm") {
        return false;
    }
    let (mut recursive, mut options, mut targets) = (false, true, Vec::new());
    for word in rest {
        match word.as_str() {
            "--" if options => options = false,
            w if options && w.starts_with("--") => recursive |= w == "--recursive",
            w if options && w.len() > 1 && w.starts_with('-') => recursive |= w.contains(['r', 'R']),
            w => targets.push(w),
        }
    }
    recursive && targets.iter().any(|t| is_a_root(t))
}

/// `/`, `~`, `$HOME`, `..`-only paths and `/top`, after quotes and trailing `/`, `/.` and `/*` are dropped.
fn is_a_root(target: &str) -> bool {
    let mut t = target.trim_matches(['\'', '"']).to_owned();
    loop {
        if let Some(stripped) = t.strip_suffix("/*").or_else(|| t.strip_suffix("/.")) {
            t = stripped.to_owned();
        } else if t.len() > 1 && t.ends_with('/') {
            t.pop();
        } else {
            break;
        }
    }
    let home = ["~", "$HOME", "${HOME}"];
    matches!(t.as_str(), "" | "/")
        || home.contains(&t.as_str())
        || t.split('/').all(|s| s == "..")
        || home.iter().any(|h| t.strip_prefix(h).and_then(|r| r.strip_prefix('/')).is_some_and(|r| r.split('/').all(|s| s == "..")))
        || (t.starts_with('/') && t.len() > 1 && !t[1..].contains('/'))
}

/// `Some(reason)` when the call must be blocked. Unparseable input is allowed: a broken hook must not wedge the agent.
pub fn check(raw: &str) -> Option<String> {
    let payload: Value = serde_json::from_str(raw).ok()?;
    let tool = payload.get("tool").and_then(Value::as_str).unwrap_or("");
    let input = payload.get("input").cloned().unwrap_or(Value::Null);
    let text = |key: &str| input.get(key).and_then(Value::as_str).unwrap_or("").to_owned();

    if tool == "edit_file" {
        let path = text("path");
        if ENV_PATH.is_match(&path) {
            return Some("GUARD REFUSAL (exit 2): Direct edits to .env files are blocked.\nSecrets must be stored in the macOS Keychain using `make key` or `scripts/store-key.sh`.\n".into());
        }
        if GIT_PATH.is_match(&path) {
            return Some("GUARD REFUSAL (exit 2): Direct modifications inside .git/ are blocked.\nUse git CLI commands instead.\n".into());
        }
    }
    if tool == "run_command" {
        let command = text("cmd");
        if wipes_a_root(&command) {
            return Some("GUARD REFUSAL (exit 2): Dangerous recursive delete detected outside workspace boundaries.\n".into());
        }
        if ENV_REDIRECT.is_match(&command) {
            return Some("GUARD REFUSAL (exit 2): Shell redirection into .env is blocked. Store credentials in macOS Keychain.\n".into());
        }
    }
    None
}

/// What the guard says about one call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardVerdict {
    /// Nothing here for the guard.
    Pass,
    /// Refused without asking; the reason goes back to the model.
    Refuse(String),
    /// No rule refuses it, but the call must be asked about whatever else would allow it (an unknown tool).
    Ask(String),
}

/// Keys whose string value names a file a call writes.
fn is_path_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    matches!(key.as_str(), "path" | "file" | "filename" | "filepath" | "target_file" | "destination" | "dest") || key.ends_with("_path")
}

/// Keys whose string value is a shell command.
fn is_command_key(key: &str) -> bool {
    matches!(key.to_ascii_lowercase().as_str(), "cmd" | "command" | "script" | "shell")
}

fn edit_refusal(path: &str) -> Option<String> {
    if ENV_PATH.is_match(path) {
        return Some("GUARD REFUSAL (exit 2): Direct edits to .env files are blocked.\nSecrets must be stored in the macOS Keychain using `make key` or `scripts/store-key.sh`.\n".into());
    }
    GIT_PATH.is_match(path).then(|| "GUARD REFUSAL (exit 2): Direct modifications inside .git/ are blocked.\nUse git CLI commands instead.\n".into())
}

fn command_refusal(command: &str) -> Option<String> {
    if wipes_a_root(command) {
        return Some("GUARD REFUSAL (exit 2): Dangerous recursive delete detected outside workspace boundaries.\n".into());
    }
    ENV_REDIRECT.is_match(command).then(|| "GUARD REFUSAL (exit 2): Shell redirection into .env is blocked. Store credentials in macOS Keychain.\n".into())
}

/// Every `(key, string value)` pair in `input`, at any depth.
fn strings<'a>(input: &'a Value, out: &mut Vec<(&'a str, &'a str)>) {
    match input {
        Value::Object(map) => {
            for (k, v) in map {
                match v {
                    Value::String(s) => out.push((k.as_str(), s.as_str())),
                    other => strings(other, out),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|v| strings(v, out)),
        _ => {}
    }
}

/// The guard on one typed call. Its input is already a value, so there is no parse failure to let through (H-05):
/// an edit or command whose input is not an object is refused, and a tool of unknown kind (MCP, or anything not
/// native) is checked on every field that names a file or holds a command and then asks first (H-04).
pub fn check_call(kind: ToolKind, input: &Value) -> GuardVerdict {
    let refuse_shape = || GuardVerdict::Refuse("GUARD REFUSAL (exit 2): this call's input is not an object, so the guard cannot read it.\n".into());
    let mut fields = Vec::new();
    strings(input, &mut fields);
    let top = |key: &str| input.get(key).and_then(Value::as_str);
    match kind {
        ToolKind::Read | ToolKind::Search | ToolKind::Ask => GuardVerdict::Pass,
        ToolKind::Edit => {
            if !input.is_object() {
                return refuse_shape();
            }
            fields.iter().filter(|(k, _)| is_path_key(k)).find_map(|(_, v)| edit_refusal(v)).map_or(GuardVerdict::Pass, GuardVerdict::Refuse)
        }
        ToolKind::Execute | ToolKind::Network => {
            if !input.is_object() {
                return refuse_shape();
            }
            let command = top("cmd").or_else(|| top("command"));
            command.and_then(command_refusal).or_else(|| fields.iter().filter(|(k, _)| is_command_key(k)).find_map(|(_, v)| command_refusal(v))).map_or(GuardVerdict::Pass, GuardVerdict::Refuse)
        }
        ToolKind::Unknown => {
            let refused = fields.iter().find_map(|(k, v)| if is_path_key(k) { edit_refusal(v) } else if is_command_key(k) { command_refusal(v) } else { None });
            refused.map_or_else(|| GuardVerdict::Ask("a tool the harness does not know asks first".into()), GuardVerdict::Refuse)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(tool: &str, input: &str) -> Option<String> {
        check(&format!(r#"{{"tool":"{tool}","input":{input}}}"#))
    }

    #[test]
    fn blocks_env_git_rm_and_redirects_but_not_ordinary_calls() {
        assert!(call("edit_file", r#"{"path":"app/.env"}"#).is_some());
        assert!(call("edit_file", r#"{"path":".git/config"}"#).is_some());
        assert!(call("run_command", r#"{"cmd":"rm -rf /"}"#).is_some());
        assert!(call("run_command", r#"{"cmd":"echo K=1 >> ./cfg/.env"}"#).is_some());
        assert!(call("edit_file", r#"{"path":".git/hooks/pre-commit","target":"","replacement":"x"}"#).is_some());
        assert!(call("run_command", r#"{"cmd":"rm -rf ~"}"#).is_some());
        assert!(call("edit_file", r#"{"path":"src/main.rs"}"#).is_none());
        assert!(call("run_command", r#"{"cmd":"rm -rf target"}"#).is_none());
        assert!(check("not json").is_none() && check("").is_none());
    }

    /// L1: the spellings the old pattern missed.
    #[test]
    fn recursive_deletes_of_a_root_are_refused_however_spelled() {
        for wipe in [
            "rm -rf ~/",
            "rm -rf \"$HOME\"",
            "rm -rf ${HOME}/",
            "rm -r -f /",
            "rm -rf /*",
            "rm --recursive --force ~",
            "rm -rf ../",
            "rm -rf ../..",
            "rm -Rf /usr",
            "sudo rm -rf /",
            "cd x && /bin/rm -fr ~/*",
            "sh -c 'rm -rf ~'",
            "rm -rf -- /",
        ] {
            assert!(wipes_a_root(wipe), "{wipe}");
            assert!(matches!(check_call(ToolKind::Execute, &serde_json::json!({"cmd": wipe})), GuardVerdict::Refuse(_)), "{wipe}");
        }
        for fine in ["rm -rf target", "rm -rf ./build/", "rm -f /tmp/x", "rm ~/x", "rm -rf ~/.cache/foo", "rm -rf /tmp/x/y", "echo rm -rf /", "rm -r src/../dist"] {
            assert!(!wipes_a_root(fine), "{fine}");
        }
    }
}

#[cfg(test)]
mod typed {
    use super::*;
    use serde_json::json;

    /// H-04, B5: an MCP tool (kind Unknown) is guarded on its fields and asks first; it is never a silent pass.
    #[test]
    fn mcp_kind() {
        let refused = check_call(ToolKind::Unknown, &json!({"file_path": "secrets/.env", "content": "K=1"}));
        assert!(matches!(refused, GuardVerdict::Refuse(r) if r.contains(".env")));
        let shell = check_call(ToolKind::Unknown, &json!({"command": "rm -rf ~"}));
        assert!(matches!(shell, GuardVerdict::Refuse(r) if r.contains("recursive delete")));
        assert!(matches!(check_call(ToolKind::Unknown, &json!({"query": "how is .env loaded"})), GuardVerdict::Ask(_)), "words about .env are not a write");
        assert!(matches!(check_call(ToolKind::Unknown, &json!("not an object")), GuardVerdict::Ask(_)));
    }

    #[test]
    fn native_kinds_keep_the_old_rules_and_refuse_unreadable_input() {
        assert!(matches!(check_call(ToolKind::Edit, &json!({"path": "app/.env"})), GuardVerdict::Refuse(_)));
        assert!(matches!(check_call(ToolKind::Edit, &json!({"path": ".git/hooks/pre-commit"})), GuardVerdict::Refuse(_)));
        assert_eq!(check_call(ToolKind::Edit, &json!({"path": "src/main.rs"})), GuardVerdict::Pass);
        assert!(matches!(check_call(ToolKind::Execute, &json!({"cmd": "echo K=1 >> ./cfg/.env"})), GuardVerdict::Refuse(_)));
        assert!(matches!(check_call(ToolKind::Network, &json!({"cmd": "rm -rf /", "network": true})), GuardVerdict::Refuse(_)));
        assert_eq!(check_call(ToolKind::Execute, &json!({"cmd": "rm -rf target"})), GuardVerdict::Pass);
        assert_eq!(check_call(ToolKind::Read, &json!({"path": ".env"})), GuardVerdict::Pass, "reads are the sandbox's to refuse");
        // H-05: no parse-failure pass for a call that writes or runs.
        assert!(matches!(check_call(ToolKind::Edit, &json!(null)), GuardVerdict::Refuse(_)));
        assert!(matches!(check_call(ToolKind::Execute, &json!(["rm", "-rf", "/"])), GuardVerdict::Refuse(_)));
    }
}
