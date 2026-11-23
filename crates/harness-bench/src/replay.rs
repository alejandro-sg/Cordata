//! The scripted provider: replays each fixture task through the economizer's public pieces the way the native engine
//! assembles a request (cache-aligned system prompt, pruned tool schemas, compacted and aged tool results), and counts
//! what every request would cost. No model, no network: the replies are the script's.

use std::path::Path;

use harness_context::cache_align::{PrefixTracker, layout};
use harness_context::compactor::age;
use harness_context::toolprune::{ToolDefinition, ToolPruner};
use harness_context::{OffloadStore, Profile, estimate_tokens};
use harness_protocol::ToolKind;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::fixtures::{self, Task};

/// The static prefix of every request: stands in for the brand preamble and instruction files.
const STATIC_PREFIX: &str = "You are a coding agent running in the user's terminal. Answer concisely. Use the tools to read, \
search and edit the project and to run commands; edits and commands are shown to the user for approval first.";

/// The scripted provider's model name: picks the economizer profile.
pub const MODEL: &str = "claude-scripted";

/// What one task cost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCost {
    pub name: String,
    pub passed: bool,
    pub requests: usize,
    pub input_tokens: usize,
    pub output_tokens: usize,
    /// Bytes of system prompt plus serialized tool list, summed over requests.
    pub prefix_bytes: usize,
    pub prefix_breaks: usize,
}

fn tool_catalog() -> Vec<ToolDefinition> {
    let tool = |name: &str, kind: ToolKind, description: &str, params: &[&str]| {
        let properties: serde_json::Map<_, _> = params.iter().map(|p| ((*p).to_owned(), json!({"type": "string"}))).collect();
        ToolDefinition {
            name: name.into(),
            kind,
            description: description.into(),
            schema: json!({"type": "object", "properties": properties, "required": params}),
        }
    };
    vec![
        tool("read_file", ToolKind::Read, "Read a file of the project, optionally a line range.", &["path"]),
        tool("edit_file", ToolKind::Edit, "Replace one exact string in a file of the project.", &["path", "old", "new"]),
        tool("run_command", ToolKind::Execute, "Run a shell command in the project folder, offline unless network is set.", &["command"]),
        tool("code_search", ToolKind::Search, "Search the project's files for a regular expression.", &["query"]),
        tool("code_outline", ToolKind::Read, "List the definitions in one file.", &["path"]),
        tool("code_map", ToolKind::Search, "A ranked map of the project's definitions for a question.", &["query"]),
        tool("git_diff", ToolKind::Read, "Show the working tree's changes.", &[]),
        tool("git_log", ToolKind::Read, "Show recent commits.", &[]),
        tool("acp_registry_search", ToolKind::Search, "Search the ACP agent registry.", &["query"]),
    ]
}

enum Entry {
    User(String),
    Assistant(String),
    Result { tool: &'static str, turn: usize, text: String },
}

impl Entry {
    fn tokens(&self) -> usize {
        match self {
            Entry::User(t) | Entry::Assistant(t) => estimate_tokens(t),
            Entry::Result { text, .. } => estimate_tokens(text),
        }
    }
}

/// Replays `task` against the synthetic project at `repo`; offloaded outputs go to `offload`.
pub fn replay(task: &Task, repo: &Path, offload: &Path) -> TaskCost {
    let profile = Profile::for_model(MODEL);
    let catalog = tool_catalog();
    let mut pruner = ToolPruner::default();
    let mut tracker = PrefixTracker::default();
    let mut history: Vec<Entry> = Vec::new();
    let offload_store = OffloadStore::new(offload);
    let offload_shown = offload.display().to_string();
    let mut cost = TaskCost { name: task.name.into(), passed: task.passed, requests: 0, input_tokens: 0, output_tokens: 0, prefix_bytes: 0, prefix_breaks: 0 };
    for (turn_index, turn) in task.turns.iter().enumerate() {
        let selected = pruner.select_tools(repo, turn.prompt, &catalog, &profile);
        let tools = serde_json::to_string(&selected.iter().map(|t| json!({"name": t.name, "description": t.description, "input_schema": t.schema})).collect::<Vec<_>>())
            .expect("tool list serializes");
        history.push(Entry::User(turn.prompt.into()));
        for (round_index, round) in turn.rounds.iter().enumerate() {
            for entry in &mut history {
                if let Entry::Result { tool, turn, text } = entry
                    && let Some(digest) = age(tool, text, turn_index - *turn, &profile)
                {
                    *text = digest;
                }
            }
            let shaped = layout(STATIC_PREFIX, &[], &[format!("turn {turn_index} round {round_index}")]);
            tracker.observe(&shaped.system, &tools);
            cost.requests += 1;
            cost.prefix_bytes += shaped.system.len() + tools.len();
            cost.input_tokens += estimate_tokens(&shaped.system) + estimate_tokens(&tools) + estimate_tokens(&shaped.tail) + history.iter().map(Entry::tokens).sum::<usize>();
            let calls = serde_json::to_string(&round.calls.iter().map(|c| json!({"name": c.tool, "args": c.args})).collect::<Vec<_>>()).expect("calls serialize");
            cost.output_tokens += estimate_tokens(round.text) + if round.calls.is_empty() { 0 } else { estimate_tokens(&calls) };
            history.push(Entry::Assistant(format!("{}{}", round.text, if round.calls.is_empty() { String::new() } else { calls })));
            for call in round.calls {
                let raw = fixtures::output(call.tool, call.output_chars);
                // The offload path differs per machine; the bench counts a fixed stand-in so the numbers do not.
                let text = offload_store.offload(&raw, profile.output_chars).text.replace(&offload_shown, "<offload>");
                history.push(Entry::Result { tool: call.tool, turn: turn_index, text });
                pruner.record_tool_invoked(repo, call.tool);
            }
        }
    }
    cost.prefix_breaks = tracker.breaks;
    cost
}
