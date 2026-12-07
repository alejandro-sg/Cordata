//! `cordata-shunt hook --host H`: one PreToolUse event in, the host's document out.
//!
//! Fails open on its own errors (an event it cannot parse is allowed): the credential check needs no I/O and runs on
//! every event that parses, and a size shunt that blocks a session on a bug would be worse than one that misses.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;

use serde_json::Value;
use shunt_core::{Decision, Event, Host, Measurement, Policy, decide, hook};

use crate::files;

/// The decision for one event document, with file I/O against `default_cwd` when the event names no `cwd`.
pub fn run(policy: Policy, doc: &Value, default_cwd: &Path) -> (Decision, Event) {
    let (decision, event, _) = run_measured(policy, doc, default_cwd);
    (decision, event)
}

/// [`run`], with every measurement it took by path, so a deny's estimate does not read the same files again.
fn run_measured(policy: Policy, doc: &Value, default_cwd: &Path) -> (Decision, Event, HashMap<String, Option<Measurement>>) {
    let event = Event::from_host(doc);
    let cwd = event.cwd.as_deref().map(Path::new).unwrap_or(default_cwd).to_path_buf();
    let measured = RefCell::new(HashMap::new());
    let measure = |p: &str| *measured.borrow_mut().entry(p.to_owned()).or_insert_with(|| files::measure(&files::resolve(p, &cwd)));
    let decision = decide(policy, &event, measure, |p| files::outline(&files::resolve(p, &cwd)));
    (decision, event, measured.into_inner())
}

/// The text printed for `input` (the raw stdin), and for a deny the subscription tokens it kept out (estimated: the
/// bytes the call would have read, over four).
pub fn respond(host: Host, policy: Policy, input: &str, default_cwd: &Path) -> (String, Option<(Decision, u64)>) {
    let Ok(doc) = serde_json::from_str::<Value>(input) else {
        return (hook(host, &Decision::Allow).to_string(), None);
    };
    let (decision, event, measured) = run_measured(policy, &doc, default_cwd);
    let cwd = event.cwd.as_deref().map(Path::new).unwrap_or(default_cwd).to_path_buf();
    let avoided = match decision {
        Decision::Deny { .. } => shunt_core::reads(&event)
            .iter()
            .filter_map(|r| measured.get(&r.path).copied().unwrap_or_else(|| files::measure(&files::resolve(&r.path, &cwd))).map(|m| m.capped(r)))
            .filter_map(|m| m.bytes)
            .map(|b| b as u64 / 4)
            .sum(),
        Decision::Allow => 0,
    };
    (hook(host, &decision).to_string(), Some((decision, avoided)))
}

pub fn parse_host(text: &str) -> Result<Host, String> {
    match text {
        "claude" => Ok(Host::Claude),
        "agy" | "antigravity" => Ok(Host::Agy),
        "grok" => Ok(Host::Grok),
        other => Err(format!("unknown host {other:?}: claude, agy or grok")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_big_read_is_denied_with_its_outline_and_a_small_one_passes() {
        let dir = tempfile::tempdir().unwrap();
        let mut text = String::from("pub fn first() {}\n");
        text.push_str(&"// filler\n".repeat(1500));
        text.push_str("pub struct Last;\n");
        std::fs::write(dir.path().join("big.rs"), &text).unwrap();
        std::fs::write(dir.path().join("small.rs"), "fn a() {}\n").unwrap();
        let event = |path: &str| json!({"tool_name": "Read", "tool_input": {"file_path": path}, "cwd": dir.path()}).to_string();

        let (out, _) = respond(Host::Claude, Policy::default(), &event("big.rs"), Path::new("/"));
        let doc: Value = serde_json::from_str(&out).unwrap();
        let reason = doc["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap();
        assert!(reason.contains("1502 lines") && reason.contains("pub fn first") && reason.contains("pub struct Last"), "{reason}");

        let (out, _) = respond(Host::Grok, Policy::default(), &event("small.rs"), Path::new("/"));
        assert_eq!(out, "{}");
        let (out, _) = respond(Host::Agy, Policy::default(), &event("big.rs"), Path::new("/"));
        assert!(out.contains("\"decision\":\"deny\""), "{out}");
    }

    #[test]
    fn garbage_in_is_allowed_out() {
        assert_eq!(respond(Host::Grok, Policy::default(), "not json", Path::new("/")).0, "{}");
    }
}
