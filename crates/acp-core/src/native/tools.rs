//! Native tool registry adapter: delegates the core six tools (`read_file`, `edit_file`, `run_command`,
//! `code_search`, `code_outline`, `code_map`) to `harness-tools` and `SeatbeltSandbox` (harness RFC M4b), while
//! keeping `ask_question`, `acp_registry_search`, and the `delegate` stub until M4c retires them.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::time::Duration;

use harness_sandbox::Confinement;
pub(crate) use harness_providers::ToolSpec;
pub(crate) use harness_tools::{limit_output, offload_dir};
use harness_tools::{ToolCx, ToolRegistry};
use sandbox_seatbelt::SeatbeltSandbox;
use serde_json::{Value, json};

use crate::events::{FileDiff, ToolKind};

pub(crate) fn specs() -> Vec<ToolSpec> {
    let mut specs = harness_tools::default_specs();
    specs.extend([
        ToolSpec {
            name: Cow::Borrowed("ask_question"),
            description: Cow::Borrowed("Ask the user one or more multiple-choice or direct questions to clarify requirements, design decisions, or verify architectural intent before implementing."),
            schema: json!({"type":"object","properties":{
                "questions":{"type":"array","items":{"type":"object","properties":{
                    "question":{"type":"string","description":"The question to ask"},
                    "options":{"type":"array","items":{"type":"string"},"description":"Available choices/options for the user"},
                    "is_multi_select":{"type":"boolean","description":"Whether multiple options can be chosen"}},
                    "required":["question","options"]}}},
                "required":["questions"]}),
        },
        ToolSpec {
            name: Cow::Borrowed("acp_registry_search"),
            description: Cow::Borrowed("Search the official Agent Client Protocol (ACP) Registry (cdn.agentclientprotocol.com) \
                          for available agents, harnesses, and distributions (binary, npx, uvx)."),
            schema: json!({"type":"object","properties":{
                "query":{"type":"string","description":"search query or agent keyword"},
                "limit":{"type":"integer","description":"max results to return, default 10"}},
                "required":["query"]}),
        },
    ]);
    specs
}

pub(crate) fn kind_of(name: &str) -> ToolKind {
    match name {
        "read_file" | "code_outline" => ToolKind::Read,
        "edit_file" => ToolKind::Edit,
        "run_command" => ToolKind::Execute,
        "code_search" | "code_map" | "acp_registry_search" => ToolKind::Search,
        _ => ToolKind::Other,
    }
}

/// Mutating tools ask first; reads and searches do not.
pub(crate) fn needs_approval(name: &str) -> bool {
    matches!(kind_of(name), ToolKind::Edit | ToolKind::Execute | ToolKind::Other)
}

/// What an edit will change, for the approval card. `None` when the arguments cannot produce one.
pub(crate) fn preview(name: &str, args: &Value, cwd: &Path) -> Option<Vec<FileDiff>> {
    if name != "edit_file" {
        return None;
    }
    harness_tools::preview_edit(args, cwd)
}

/// Runs a tool. Output is already length-limited by [`limit_output`] at the call site. `writable` is the person's
/// `chat.writable`: what a command may write besides the project, temporary folders and caches.
pub(crate) async fn execute(name: &str, args: &Value, cwd: &Path, writable: &[PathBuf]) -> Result<String, String> {
    match name {
        "ask_question" => {
            let fallback = args.get("questions").and_then(|q| serde_json::to_string(q).ok()).unwrap_or_else(|| "question completed".into());
            Ok(fallback)
        }
        "delegate" => Err("delegate is not implemented: Cordata has no sub-agent reviewer".into()),
        "acp_registry_search" => {
            let query = args.get("query").and_then(Value::as_str).ok_or_else(|| "missing string argument `query`".to_owned())?;
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(10) as usize;
            let catalog = crate::acp_registry::AcpRegistryCatalog::standard();
            let results = catalog.search(query, limit);
            if results.is_empty() {
                Ok(format!("No ACP agents found matching '{query}'. Check registry at https://cdn.agentclientprotocol.com"))
            } else {
                let mut out = format!("Found {} ACP agent(s):\n", results.len());
                for a in results {
                    out.push_str(&format!(
                        "- {} (v{}, {})\n  ID: {}\n  Description: {}\n",
                        a.name, a.version, a.distribution.as_str(), a.id, a.description
                    ));
                    if let Some(repo) = &a.repository {
                        out.push_str(&format!("  Repository: {repo}\n"));
                    }
                }
                Ok(out)
            }
        }
        other => {
            let registry = ToolRegistry::with_builtins();
            let confinement = Confinement {
                project: cwd.to_path_buf(),
                write_roots: writable.to_vec(),
                network: crate::policy::wants_network(args),
                timeout: Duration::from_secs(600),
            };
            registry.run(other, ToolCx::new(cwd), args.clone(), &SeatbeltSandbox, &confinement).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn delegate_is_an_honest_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = execute("delegate", &json!({"task": "audit the diff"}), dir.path(), &[]).await.unwrap_err();
        assert!(err.contains("not implemented"), "{err}");
        assert!(!specs().iter().any(|s| s.name == "delegate"));
    }

    #[test]
    fn approval_policy() {
        assert!(!needs_approval("read_file") && !needs_approval("code_search") && !needs_approval("code_outline"));
        assert!(!needs_approval("code_map"), "a map only reads");
        assert!(needs_approval("edit_file") && needs_approval("run_command") && needs_approval("mystery"));
    }

    #[tokio::test]
    async fn acp_registry_search_discovers_agents() {
        let dir = tempfile::tempdir().unwrap();
        let out = execute("acp_registry_search", &json!({"query": "cordata"}), dir.path(), &[]).await.unwrap();
        assert!(out.contains("Cordata Native Agent") && out.contains("binary"));
        assert!(!needs_approval("acp_registry_search"));
    }
}
