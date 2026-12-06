//! What the relay keeps from a Claude Code transcript (decision 11): the person's prompts, the latest todo list or
//! plan, the commands and edits that failed, and the last reply. Deterministic, no model. Pure: the caller reads the
//! file (only the one Claude named, see `super::transcript_allowed`) and hands the text in.
//!
//! Only `user` and `assistant` lines of the main conversation are read. Every other line type (`api-request`,
//! `attachment`, account or bookkeeping lines) is skipped whole, never searched. Sub-agent turns (`isSidechain`) and
//! meta lines are skipped. The caller scrubs and fences everything kept here.

use std::collections::HashMap;

use serde_json::Value;

pub const MAX_PROMPTS: usize = 8;
pub const MAX_FAILURES: usize = 12;
pub const MAX_TEXT: usize = 2_000;
const MAX_LINE: usize = 300;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Extract {
    /// The person's own prompts, oldest first, at most [`MAX_PROMPTS`].
    pub prompts: Vec<String>,
    /// The newest `TodoWrite` list: `(status, content)`.
    pub todos: Vec<(String, String)>,
    /// The newest plan the session settled on (`ExitPlanMode`).
    pub plan: Option<String>,
    /// `Bash: cargo test -p x → error: …`, newest last.
    pub failures: Vec<String>,
    /// The last thing Claude said in text.
    pub last_reply: Option<String>,
    /// The session's model id, from the newest assistant line.
    pub model: Option<String>,
    /// Non-empty lines read, and how many of them were not understood: not JSON (the cut first line of a tail
    /// included), or a `user`/`assistant` line whose `message` has a shape this reader does not know. A high share
    /// means Claude's format changed.
    pub lines: usize,
    pub not_understood: usize,
}

impl Extract {
    /// True when more than 20% of the lines, and more than 5, were not understood.
    pub fn format_drifted(&self) -> bool {
        self.not_understood > 5 && self.not_understood * 5 > self.lines
    }
}

fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_owned();
    }
    text.chars().take(max).collect::<String>() + " …"
}

fn first_line(text: &str) -> &str {
    text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("")
}

/// Tags Claude Code wraps around its own lines in the person's turn (slash-command echoes, reminders, background
/// notices). Pasted text (`<pasted_content …>`) is the person's and is kept.
const HARNESS_TAGS: [&str; 6] = ["<command-", "<local-command-", "<system-reminder", "<task-notification", "<bash-", "<user-memory-input"];

/// A prompt the person typed or pasted, not a command echo, a reminder, or an interruption marker.
fn typed(text: &str) -> Option<&str> {
    let text = text.trim();
    let harness = HARNESS_TAGS.iter().any(|t| text.starts_with(t));
    (!text.is_empty() && !harness && !text.starts_with("[Request interrupted") && !text.starts_with("Caveat:")).then_some(text)
}

/// What a tool call was about, in one short line.
fn call_summary(name: &str, input: &Value) -> String {
    let field = ["command", "file_path", "path", "pattern", "url", "description"]
        .iter()
        .find_map(|k| input.get(*k).and_then(Value::as_str));
    match field {
        Some(f) => format!("{name}: {}", clip(first_line(f), 160)),
        None => name.to_owned(),
    }
}

fn result_text(block: &Value) -> String {
    match block.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// The transcript's JSONL text (may start mid-line: the first partial line is skipped by the JSON parse).
pub fn extract(text: &str) -> Extract {
    let mut out = Extract::default();
    let mut calls: HashMap<String, String> = HashMap::new();
    let mut prompts: Vec<String> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        out.lines += 1;
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            out.not_understood += 1;
            continue;
        };
        let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
        if !matches!(kind, "user" | "assistant") {
            continue;
        }
        if entry.get("isSidechain").and_then(Value::as_bool) == Some(true) || entry.get("isMeta").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(message) = entry.get("message") else {
            out.not_understood += 1;
            continue;
        };
        match (kind, message.get("content")) {
            ("user", Some(Value::String(s))) => {
                if let Some(p) = typed(s) {
                    prompts.push(clip(p, MAX_TEXT));
                }
            }
            ("user", Some(Value::Array(blocks))) => {
                for block in blocks {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(p) = block.get("text").and_then(Value::as_str).and_then(typed) {
                                prompts.push(clip(p, MAX_TEXT));
                            }
                        }
                        // The person's answers to a question Claude asked are their decisions.
                        Some("tool_result")
                            if block.get("tool_use_id").and_then(Value::as_str).and_then(|id| calls.get(id)).is_some_and(|c| c == "AskUserQuestion") =>
                        {
                            let answer = result_text(block);
                            if !answer.trim().is_empty() {
                                prompts.push(clip(&format!("(answered) {}", answer.trim()), MAX_TEXT));
                            }
                        }
                        Some("tool_result") if block.get("is_error").and_then(Value::as_bool) == Some(true) => {
                            let id = block.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                            let call = calls.get(id).cloned().unwrap_or_else(|| "tool".into());
                            let why = result_text(block);
                            // A refusal by the person is not a failed attempt.
                            if why.contains("user doesn't want to proceed") || why.contains("was rejected") {
                                continue;
                            }
                            failures.push(clip(&format!("{call} → {}", first_line(&why)), MAX_LINE));
                        }
                        _ => {}
                    }
                }
            }
            ("assistant", Some(Value::Array(blocks))) => {
                if let Some(model) = message.get("model").and_then(Value::as_str).filter(|m| m.starts_with("claude-")) {
                    out.model = Some(model.to_owned());
                }
                for block in blocks {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(t) = block.get("text").and_then(Value::as_str).filter(|t| !t.trim().is_empty()) {
                                out.last_reply = Some(clip(t, MAX_TEXT));
                            }
                        }
                        Some("tool_use") => {
                            let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                            let input = block.get("input").cloned().unwrap_or(Value::Null);
                            if let Some(id) = block.get("id").and_then(Value::as_str) {
                                calls.insert(id.to_owned(), call_summary(name, &input));
                            }
                            match name {
                                "TodoWrite" => {
                                    out.todos = input
                                        .get("todos")
                                        .and_then(Value::as_array)
                                        .into_iter()
                                        .flatten()
                                        .filter_map(|t| {
                                            let content = t.get("content").and_then(Value::as_str)?;
                                            let status = t.get("status").and_then(Value::as_str).unwrap_or("pending");
                                            Some((status.to_owned(), clip(content, MAX_LINE)))
                                        })
                                        .take(40)
                                        .collect();
                                }
                                "ExitPlanMode" => {
                                    if let Some(plan) = input.get("plan").and_then(Value::as_str) {
                                        out.plan = Some(clip(plan, MAX_TEXT * 2));
                                    }
                                }
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => out.not_understood += 1,
        }
    }
    let skip = prompts.len().saturating_sub(MAX_PROMPTS);
    out.prompts = prompts.into_iter().skip(skip).collect();
    let skip = failures.len().saturating_sub(MAX_FAILURES);
    out.failures = failures.into_iter().skip(skip).collect();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn lines(items: &[Value]) -> String {
        items.iter().map(Value::to_string).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn lines_it_cannot_read_are_counted_and_a_high_share_is_drift() {
        let ok = json!({"type": "user", "message": {"content": "hi"}}).to_string();
        let unknown = json!({"type": "assistant", "message": {"content": {"parts": []}}}).to_string();
        let no_message = json!({"type": "user", "content": "hi"}).to_string();
        let skipped = json!({"type": "attachment"}).to_string();
        let e = extract(&[ok.as_str(), "not json", &unknown, &no_message, &skipped, ""].join("\n"));
        assert_eq!((e.lines, e.not_understood), (5, 3), "other line types are understood-and-skipped");
        assert!(!e.format_drifted(), "three is not enough");
        let many = vec![unknown.as_str(); 8].into_iter().chain([ok.as_str(); 4]).collect::<Vec<_>>().join("\n");
        assert!(extract(&many).format_drifted());
        let few = vec![unknown.as_str(); 8].into_iter().chain([ok.as_str(); 80]).collect::<Vec<_>>().join("\n");
        assert!(!extract(&few).format_drifted(), "8 of 88 is under 20%");
    }

    #[test]
    fn keeps_prompts_plan_failures_and_the_last_reply() {
        let text = lines(&[
            json!({"type": "user", "message": {"role": "user", "content": "add a --dry-run flag to export"}}),
            json!({"type": "user", "message": {"content": "<command-name>/model</command-name>"}}),
            json!({"type": "user", "message": {"content": [{"type": "text", "text": "<local-command-stdout>Set model</local-command-stdout>"}]}}),
            json!({"type": "user", "message": {"content": "\n<pasted_content id=\"1\">\nthe handoff\n</pasted_content>"}}),
            json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "q", "name": "AskUserQuestion", "input": {"questions": []}}]}}),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "q", "content": "Trigger=\"Notify only\""}]}}),
            json!({"type": "assistant", "message": {"model": "claude-opus-5-5", "content": [
                {"type": "text", "text": "Looking at export.rs."},
                {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "cargo test -p export\nsecond line"}},
                {"type": "tool_use", "id": "t2", "name": "TodoWrite", "input": {"todos": [
                    {"content": "parse the flag", "status": "completed"}, {"content": "skip writes", "status": "in_progress"}]}},
            ]}}),
            json!({"type": "user", "message": {"content": [
                {"type": "tool_result", "tool_use_id": "t1", "is_error": true, "content": "error[E0425]: cannot find value `dry`\n  --> src/export.rs:3"},
                {"type": "tool_result", "tool_use_id": "t2", "content": "ok"}]}}),
            json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "Fixed the name; tests pass."}]}}),
        ]);
        let e = extract(&text);
        assert_eq!(
            e.prompts,
            vec!["add a --dry-run flag to export", "<pasted_content id=\"1\">\nthe handoff\n</pasted_content>", "(answered) Trigger=\"Notify only\""]
        );
        assert_eq!(e.todos, vec![("completed".into(), "parse the flag".into()), ("in_progress".into(), "skip writes".into())]);
        assert_eq!(e.failures, vec!["Bash: cargo test -p export → error[E0425]: cannot find value `dry`"]);
        assert_eq!(e.last_reply.as_deref(), Some("Fixed the name; tests pass."));
        assert_eq!(e.model.as_deref(), Some("claude-opus-5-5"));
    }

    #[test]
    fn other_line_types_side_chains_and_refusals_are_skipped() {
        let text = lines(&[
            json!({"type": "api-request", "account": {"email": "someone@example.com"}, "message": {"content": "leak"}}),
            json!({"type": "attachment", "message": {"content": "also not read"}}),
            json!({"type": "user", "isSidechain": true, "message": {"content": "sub-agent brief"}}),
            json!({"type": "user", "isMeta": true, "message": {"content": "meta"}}),
            json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "e", "name": "Edit", "input": {"file_path": "a.rs"}}]}}),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "e", "is_error": true,
                "content": "The user doesn't want to proceed with this tool use."}]}}),
            json!({"type": "user", "message": {"content": [{"type": "text", "text": "[Request interrupted by user]"}]}}),
        ]);
        let e = extract(&("{\"partial\": tru".to_owned() + "\n" + &text));
        assert_eq!(e, Extract { lines: 8, not_understood: 1, ..Extract::default() }, "only the cut first line is not understood");
        assert!(!e.format_drifted());
    }

    #[test]
    fn only_the_newest_prompts_and_failures_are_kept() {
        let items: Vec<Value> = (0..20).map(|i| json!({"type": "user", "message": {"content": format!("prompt {i}")}})).collect();
        let e = extract(&lines(&items));
        assert_eq!(e.prompts.len(), MAX_PROMPTS);
        assert_eq!(e.prompts.last().map(String::as_str), Some("prompt 19"));
    }
}
