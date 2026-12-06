//! `cordata-shunt install` (shunt plan S8): put the deny hook into a host's settings, only after the person approves
//! the exact path.
//!
//! Claude Code: `.claude/settings.json` in a project, `~/.claude/settings.json` for the user (current doc). Grok 2.0.13:
//! a file of its own in `.grok/hooks/` or `~/.grok/hooks/`, Claude-shaped (`{"hooks":{"PreToolUse":[…]}}`), from the
//! docs embedded in the `grok` binary; Grok maps `Read`/`Bash` matchers to `read_file`/`run_terminal_cmd`, reads
//! `permissionDecision`, and also loads Claude's settings hooks, so install one or the other, not both. Project hooks
//! run only once the folder is trusted (`/hooks-trust`). Antigravity's hook file is not confirmed, so `install` refuses
//! it and `--print` shows the document. Nothing is installed by default (decision 8).

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use shunt_core::{Decision, Host, hook};

/// The marker that identifies this hook in a settings file (so install is idempotent and removal finds it).
const MARK: &str = "cordata-shunt";

/// Grok's hook file for this binary (one file per hook set in `.grok/hooks/`).
const GROK_FILE: &str = "cordata-shunt.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Project,
    User,
}

/// Where a host's hook goes, when that is confirmed.
pub fn target(host: Host, scope: Scope, cwd: &Path, user_home: Option<&Path>) -> Result<PathBuf, String> {
    match (host, scope) {
        (Host::Claude, Scope::Project) => Ok(cwd.join(".claude").join("settings.json")),
        (Host::Claude, Scope::User) => user_home.map(|h| h.join(".claude").join("settings.json")).ok_or_else(|| "no home folder".into()),
        (Host::Agy, _) => Err("Antigravity's hook file path is not confirmed from a current doc or a captured fixture (shunt plan S8). \
                               `cordata-shunt install --host agy --print` shows the document; place it yourself."
            .into()),
        (Host::Grok, Scope::Project) => Ok(cwd.join(".grok").join("hooks").join(GROK_FILE)),
        (Host::Grok, Scope::User) => {
            user_home.map(|h| h.join(".grok").join("hooks").join(GROK_FILE)).ok_or_else(|| "no home folder".into())
        }
    }
}

/// Claude Code's `PreToolUse` entry for this binary: Read and Bash go through the hook.
pub fn claude_entry(binary: &Path) -> Value {
    entry(Host::Claude, binary)
}

/// The `PreToolUse` entry for `host` (Claude's or Grok's; both read this shape).
pub fn entry(host: Host, binary: &Path) -> Value {
    let name = match host {
        Host::Claude => "claude",
        Host::Agy => "agy",
        Host::Grok => "grok",
    };
    json!({
        "matcher": "Read|Bash",
        "hooks": [{"type": "command", "command": format!("{} hook --host {name}", shell_quote(&binary.to_string_lossy())), "timeout": 10}],
    })
}

/// Another settings file the host also loads hooks from, when this hook there would make it run twice.
pub fn also_loaded(host: Host, scope: Scope, cwd: &Path, user_home: Option<&Path>) -> Option<PathBuf> {
    (host == Host::Grok).then(|| target(Host::Claude, scope, cwd, user_home).ok()).flatten()
}

/// The project's MCP server file. Claude Code reads it (and asks once before it starts a project server); Grok reads
/// Claude's MCP configuration too.
pub fn mcp_target(cwd: &Path) -> PathBuf {
    cwd.join(".mcp.json")
}

const MCP_NAME: &str = "cordata_shunt";

/// `doc` (a `.mcp.json`) with the shunt's server added or replaced, every other server kept.
pub fn with_mcp(mut doc: Value, binary: &Path) -> Result<Value, String> {
    if doc.is_null() {
        doc = json!({});
    }
    let root = doc.as_object_mut().ok_or("the MCP file is not a JSON object")?;
    let servers = root.entry("mcpServers").or_insert_with(|| json!({}));
    let servers = servers.as_object_mut().ok_or("`mcpServers` is not an object")?;
    servers.insert(MCP_NAME.into(), json!({"command": binary.to_string_lossy(), "args": ["mcp"]}));
    Ok(doc)
}

/// `doc` without the shunt's server; an emptied file becomes `{}`.
pub fn without_mcp(mut doc: Value) -> Value {
    if let Some(servers) = doc.get_mut("mcpServers").and_then(Value::as_object_mut) {
        servers.remove(MCP_NAME);
        if servers.is_empty() {
            doc.as_object_mut().map(|d| d.remove("mcpServers"));
        }
    }
    doc
}

pub fn has_mcp(doc: &Value) -> bool {
    doc.pointer(&format!("/mcpServers/{MCP_NAME}")).is_some()
}

/// Whether `settings` already holds this hook.
pub fn has_hook(settings: &Value) -> bool {
    settings.pointer("/hooks/PreToolUse").and_then(Value::as_array).is_some_and(|l| l.iter().any(is_ours))
}

/// One word for `/bin/sh`: left bare when plain, else single-quoted.
pub fn shell_quote(s: &str) -> String {
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c)) { s.to_owned() } else { format!("'{}'", s.replace('\'', r"'\''")) }
}

fn is_ours(entry: &Value) -> bool {
    entry["hooks"].as_array().into_iter().flatten().any(|h| h["command"].as_str().is_some_and(|c| c.contains(MARK) && c.contains(" hook --host ")))
}

/// `settings` with this hook added (or replaced), every other key and hook kept.
pub fn with_hook(mut settings: Value, entry: Value) -> Result<Value, String> {
    if settings.is_null() {
        settings = json!({});
    }
    let root = settings.as_object_mut().ok_or("the settings file is not a JSON object")?;
    let hooks = root.entry("hooks").or_insert_with(|| json!({}));
    let hooks = hooks.as_object_mut().ok_or("`hooks` is not an object")?;
    let list = hooks.entry("PreToolUse").or_insert_with(|| json!([]));
    let list = list.as_array_mut().ok_or("`hooks.PreToolUse` is not a list")?;
    list.retain(|e| !is_ours(e));
    list.push(entry);
    Ok(settings)
}

/// `settings` with this hook taken out, and empty containers it leaves dropped.
pub fn without_hook(mut settings: Value) -> Value {
    if let Some(list) = settings.pointer_mut("/hooks/PreToolUse").and_then(Value::as_array_mut) {
        list.retain(|e| !is_ours(e));
        if list.is_empty() {
            settings["hooks"].as_object_mut().map(|h| h.remove("PreToolUse"));
        }
    }
    if settings.get("hooks").and_then(Value::as_object).is_some_and(|h| h.is_empty()) {
        settings.as_object_mut().map(|s| s.remove("hooks"));
    }
    settings
}

/// What `--print` shows for a host: its settings entry (Claude) and the deny document it would receive.
pub fn print_doc(host: Host, binary: &Path) -> Value {
    let deny = hook(host, &Decision::Deny { reason: "src/big.rs is 3000 lines (limit 1200). …outline…".into() });
    match host {
        Host::Claude | Host::Grok => json!({"settings_entry": {"hooks": {"PreToolUse": [entry(host, binary)]}}, "deny_document": deny}),
        Host::Agy => json!({"command": format!("{} hook --host agy", shell_quote(&binary.to_string_lossy())), "deny_document": deny,
                            "note": "register as a PreToolUse command hook in Antigravity's settings; the path is not confirmed here"}),
    }
}

pub fn read_settings(path: &Path) -> Result<Value, String> {
    match std::fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => Ok(json!({})),
        Ok(text) => serde_json::from_str(&text).map_err(|e| format!("{}: not JSON ({e}); not touching it", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

pub fn write_settings(path: &Path, settings: &Value) -> Result<(), String> {
    // A dotfiles symlink stays a symlink: write the file it points to.
    let resolved = std::fs::canonicalize(path).ok();
    let path = resolved.as_deref().unwrap_or(path);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let text = format!("{}\n", serde_json::to_string_pretty(settings).expect("serializes"));
    let tmp = path.with_extension("json.cordata-shunt.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// [`write_settings`] for a file another program may also write: `next` was made from `base`, which was read before
/// a prompt or a long step. Just before writing, read the file again; if it is no longer `base`, run `edit` once more on
/// the fresh content instead of putting `next` over what the other writer did. No lock is taken on the file.
pub fn write_settings_rebased(path: &Path, base: &Value, next: &Value, edit: impl FnOnce(Value) -> Result<Value, String>) -> Result<(), String> {
    let fresh = read_settings(path)?;
    if &fresh == base {
        return write_settings(path, next);
    }
    write_settings(path, &edit(fresh)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_symlinked_settings_file_stays_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles-settings.json");
        let link = dir.path().join("settings.json");
        std::fs::write(&real, "{}").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write_settings(&link, &json!({"a": 1})).unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(read_settings(&real).unwrap(), json!({"a": 1}));
    }

    #[test]
    fn a_change_made_while_we_waited_is_kept_not_clobbered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let bin = Path::new("/opt/cordata/bin/cordata-shunt");
        let base = json!({"model": "opus"});
        write_settings(&path, &base).unwrap();
        let next = with_hook(base.clone(), claude_entry(bin)).unwrap();
        // The other writer adds a key after we read `base`.
        write_settings(&path, &json!({"model": "opus", "theme": "dark"})).unwrap();
        write_settings_rebased(&path, &base, &next, |fresh| with_hook(fresh, claude_entry(bin))).unwrap();
        let got = read_settings(&path).unwrap();
        assert_eq!(got["theme"], "dark", "their change survives");
        assert!(has_hook(&got), "our edit is applied on top");
        // Unchanged since the read: `next` is written as is.
        let calls = std::cell::Cell::new(0);
        write_settings_rebased(&path, &got, &json!({"x": 1}), |v| { calls.set(1); Ok(v) }).unwrap();
        assert_eq!((read_settings(&path).unwrap(), calls.get()), (json!({"x": 1}), 0));
    }

    #[test]
    fn install_keeps_other_hooks_and_is_idempotent_and_removable() {
        let bin = Path::new("/opt/cordata/bin/cordata-shunt");
        let theirs = json!({"model": "opus", "hooks": {"PreToolUse": [{"matcher": "Edit", "hooks": [{"type": "command", "command": "fmt"}]}]}});
        let once = with_hook(theirs.clone(), claude_entry(bin)).unwrap();
        let twice = with_hook(once.clone(), claude_entry(bin)).unwrap();
        assert_eq!(once, twice);
        assert_eq!(once["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);
        assert_eq!(once["model"], "opus");
        assert_eq!(without_hook(once), theirs);
        assert_eq!(without_hook(with_hook(json!({}), claude_entry(bin)).unwrap()), json!({}));
    }

    #[test]
    fn targets_by_host() {
        assert!(target(Host::Agy, Scope::Project, Path::new("/p"), None).is_err());
        assert_eq!(target(Host::Grok, Scope::User, Path::new("/p"), Some(Path::new("/h"))).unwrap(), Path::new("/h/.grok/hooks/cordata-shunt.json"));
        assert_eq!(also_loaded(Host::Grok, Scope::Project, Path::new("/p"), None).unwrap(), Path::new("/p/.claude/settings.json"));
        assert!(entry(Host::Grok, Path::new("/b/cordata-shunt"))["hooks"][0]["command"].as_str().unwrap().ends_with("hook --host grok"));
        assert!(has_hook(&with_hook(json!({}), entry(Host::Grok, Path::new("/b/cordata-shunt"))).unwrap()));
        assert_eq!(target(Host::Claude, Scope::Project, Path::new("/p"), None).unwrap(), Path::new("/p/.claude/settings.json"));
    }
}
