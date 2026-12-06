//! What the shunt is doing for one project, for `cordata status --json` and the TUI floor: which hosts have the hook,
//! whether the MCP server is registered, the backend model, and the ledger's totals and latest entries. Reads only.

use std::path::Path;

use serde_json::{Value, json};
use shunt_core::Host;

use crate::{config, install, ledger};

/// `cwd` is the project, `home` Cordata's home (the ledger and modes), `user_home` the person's home.
pub fn state(cwd: &Path, home: Option<&Path>, user_home: Option<&Path>) -> Value {
    let hook = |host: Host, scope: install::Scope| {
        install::target(host, scope, cwd, user_home)
            .ok()
            .and_then(|p| install::read_settings(&p).ok())
            .is_some_and(|s| install::has_hook(&s))
    };
    let hosts: serde_json::Map<String, Value> = [(Host::Claude, "claude"), (Host::Grok, "grok")]
        .into_iter()
        .map(|(host, name)| {
            // Grok also runs the hooks in Claude's settings (its Claude compatibility), so Claude's hook covers it.
            let scope = if hook(host, install::Scope::Project) {
                "project"
            } else if hook(host, install::Scope::User) {
                "user"
            } else if host == Host::Grok && hook(Host::Claude, install::Scope::Project) {
                "via claude"
            } else if host == Host::Grok && hook(Host::Claude, install::Scope::User) {
                "via claude user"
            } else {
                "off"
            };
            (name.to_owned(), json!(scope))
        })
        .collect();
    let mcp = install::read_settings(&install::mcp_target(cwd)).is_ok_and(|s| install::has_mcp(&s));
    let config = config::Config::load(home);
    let backend = config.as_ref().map(|c| c.backend.model.clone()).unwrap_or_default();
    let mut ledger = home.map(ledger::totals).unwrap_or_else(|| json!({}));
    if let Some(home) = home {
        ledger["recent"] = json!(ledger::recent(home, 5));
    }
    json!({
        "hooks": hosts,
        "mcp": mcp,
        "backend": backend,
        "config_error": config.err(),
        "ledger": ledger,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_reads_hooks_mcp_and_ledger() {
        let project = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let bin = Path::new("/b/cordata-shunt");
        let off = state(project.path(), Some(home.path()), None);
        assert_eq!(off["hooks"]["claude"], "off");
        assert_eq!(off["mcp"], false);
        assert!(off["backend"].as_str().unwrap().starts_with("ollama_cloud::"));

        let settings = project.path().join(".claude/settings.json");
        install::write_settings(&settings, &install::with_hook(json!({}), install::entry(Host::Claude, bin)).unwrap()).unwrap();
        install::write_settings(&install::mcp_target(project.path()), &install::with_mcp(json!({}), bin).unwrap()).unwrap();
        ledger::append(home.path(), &ledger::Entry { kind: "deny".into(), host: Some("claude".into()), avoided_est: 9, ..Default::default() })
            .unwrap();
        let on = state(project.path(), Some(home.path()), None);
        assert_eq!((on["hooks"]["claude"].as_str(), on["hooks"]["grok"].as_str()), (Some("project"), Some("via claude")));
        assert_eq!(on["mcp"], true);
        assert_eq!(on["ledger"]["denies"], 1);
        assert_eq!(on["ledger"]["recent"][0]["kind"], "deny");
    }
}
