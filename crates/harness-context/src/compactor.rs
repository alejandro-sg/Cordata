//! Window-aware, pair-safe conversation compaction, tool-result aging, and output offloading delegation
//! (harness RFC M5, B4, T2).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use harness_protocol::Msg;

use crate::offload::OffloadStore;
use crate::profile::Profile;

/// Aged results shorter than this are left alone.
const AGE_MIN_CHARS: usize = 200;

/// Fraction of `Provider::window()` at which history compaction triggers (`0.8`).
pub const COMPACT_THRESHOLD_RATIO: f64 = 0.8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compacted {
    pub text: String,
    /// Where the full output was written, when it was offloaded and the write worked.
    pub offloaded: Option<PathBuf>,
}

/// Output over `limit` characters is offloaded via [`OffloadStore`].
pub fn compact(output: &str, limit: usize, offload_dir: &Path) -> Compacted {
    let outcome = OffloadStore::new(offload_dir).offload(output, limit);
    Compacted { text: outcome.text, offloaded: outcome.path }
}

/// One line standing in for an old result: its first meaningful line and its size.
pub fn digest(output: &str) -> String {
    let first = output.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("(empty)");
    let first: String = first.chars().take(100).collect();
    format!("{first} …[aged: {} lines, {} chars; run the tool again if you need it]", output.lines().count(), output.chars().count())
}

/// The replacement for a result that is `turns_old` turns old, or `None` to keep it as it is.
pub fn age(tool: &str, output: &str, turns_old: usize, profile: &Profile) -> Option<String> {
    let is_read = matches!(tool, "read_file" | "code_search" | "code_outline" | "code_map");
    let eligible = turns_old > profile.age_after_turns && (!profile.age_reads_only || is_read);
    (eligible && output.chars().count() >= AGE_MIN_CHARS && !output.contains("…[aged:")).then(|| digest(output))
}

/// Ages older tool results in-place across `history` according to `profile`.
///
/// Only runs on uncached local small models (`ProviderKind::Ollama`). On hosted providers with prompt caching
/// (`Anthropic`, `Gemini`, OpenAI), mutating earlier history messages invalidates the cached prefix on every turn;
/// hosted models keep history append-only and rely on threshold compaction instead.
pub fn age_history(history: &mut [Msg], profile: &Profile) {
    if profile.kind != crate::profile::ProviderKind::Ollama {
        return;
    }
    let total_user_turns = history.iter().filter(|m| matches!(m, Msg::User { .. })).count();
    let mut current_turn = 0;
    let mut tool_names: HashMap<String, String> = HashMap::new();

    for msg in history.iter_mut() {
        match msg {
            Msg::User { .. } => {
                current_turn += 1;
            }
            Msg::Assistant { calls, .. } => {
                for c in calls {
                    tool_names.insert(c.id.clone(), c.name.clone());
                }
            }
            Msg::ToolResult { id, output } => {
                let turns_old = total_user_turns.saturating_sub(current_turn);
                let tool_name = tool_names.get(id).map(String::as_str).unwrap_or("tool");
                if let Some(aged) = age(tool_name, output, turns_old, profile) {
                    *output = aged;
                }
            }
        }
    }
}

/// `0.8 * window_tokens`, the token threshold at which compaction triggers (T2).
pub fn compaction_threshold(window_tokens: usize) -> usize {
    window_tokens.saturating_mul(4) / 5
}

/// Rough token estimate for a single [`Msg`].
pub fn msg_tokens(msg: &Msg) -> usize {
    let est = |text: &str| text.len().div_ceil(4);
    match msg {
        Msg::User { text } => est(text),
        Msg::Assistant { text, calls } => {
            est(text) + calls.iter().map(|c| est(&c.name) + est(&c.args.to_string())).sum::<usize>()
        }
        Msg::ToolResult { output, .. } => est(output),
    }
}

/// Rough token estimate for a slice of conversation messages.
pub fn history_tokens(history: &[Msg]) -> usize {
    history.iter().map(msg_tokens).sum()
}

/// True when splitting `history` at `idx` (`0 < idx < history.len()`) never orphans a `ToolResult` from its
/// `Assistant` `Call` (B4).
pub fn is_pair_safe_cut(history: &[Msg], idx: usize) -> bool {
    if idx == 0 || idx >= history.len() {
        return false;
    }
    if matches!(history[idx], Msg::ToolResult { .. }) {
        return false;
    }
    let dropped_calls: HashSet<&str> = history[..idx]
        .iter()
        .filter_map(|m| match m {
            Msg::Assistant { calls, .. } => Some(calls.iter().map(|c| c.id.as_str())),
            _ => None,
        })
        .flatten()
        .collect();
    !history[idx..]
        .iter()
        .any(|m| matches!(m, Msg::ToolResult { id, .. } if dropped_calls.contains(id.as_str())))
}

/// Result of compacting conversation history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionOutcome {
    pub before_tokens: usize,
    pub after_tokens: usize,
    pub summary: String,
    pub dropped_messages: usize,
}

/// Deterministic structured summary of dropped conversation turns.
pub fn summarize_history(history: &[Msg]) -> String {
    let mut files = BTreeSet::new();
    let mut decisions = Vec::new();
    let mut goal = String::new();
    for m in history {
        match m {
            Msg::User { text } => {
                if goal.is_empty() {
                    if text.starts_with("[Prior conversation summary]:") {
                        if let Some(prior_goal) = text.lines().find_map(|l| l.strip_prefix("Goal: ")) {
                            goal = prior_goal.chars().take(120).collect();
                        }
                    } else {
                        goal = text.lines().next().unwrap_or(text).chars().take(120).collect();
                    }
                }
            }
            Msg::Assistant { text, calls } => {
                for c in calls {
                    if let Some(path) = c.args.get("path").and_then(serde_json::Value::as_str) {
                        files.insert(path.to_string());
                    }
                }
                for line in text.lines().filter(|l| l.contains("decid") || l.contains("Decision")) {
                    decisions.push(line.trim().chars().take(100).collect::<String>());
                }
            }
            Msg::ToolResult { .. } => {}
        }
    }
    format!(
        "Summary of prior conversation:\nGoal: {goal}\nDecisions: {}\nFiles touched: {}\nOpen questions: None\nNext step: Continuing from current context.",
        if decisions.is_empty() { "Iterative implementation".to_string() } else { decisions.join("; ") },
        if files.is_empty() { "(none)".to_string() } else { files.into_iter().collect::<Vec<_>>().join(", ") }
    )
}

/// Compacts `history` when its estimated tokens reach `0.8 * window_tokens` (B4, T2).
/// Cuts at turn boundaries when available, falling back to pair-safe round boundaries in long single-turn loops,
/// and never splits an `Assistant` tool call from its `ToolResult`.
pub fn compact_history(history: &mut Vec<Msg>, window_tokens: usize) -> Option<CompactionOutcome> {
    let threshold = compaction_threshold(window_tokens).max(1);
    compact_history_at(history, threshold)
}

/// Compacts `history` when its estimated tokens are `>= threshold_tokens`.
pub fn compact_history_at(history: &mut Vec<Msg>, threshold_tokens: usize) -> Option<CompactionOutcome> {
    let before_tokens = history_tokens(history);
    if before_tokens < threshold_tokens {
        return None;
    }
    compact_with_target(history, before_tokens, threshold_tokens / 2)
}

/// Forces compaction regardless of threshold (e.g., on provider `ContextOverflow`), keeping at least the most
/// recent turn or pair-safe tool round.
pub fn force_compact_history(history: &mut Vec<Msg>) -> Option<CompactionOutcome> {
    let before_tokens = history_tokens(history);
    compact_with_target(history, before_tokens, 0)
}

fn compact_with_target(history: &mut Vec<Msg>, before_tokens: usize, target_kept_tokens: usize) -> Option<CompactionOutcome> {
    if history.len() <= 1 {
        return None;
    }
    let user_cuts: Vec<usize> = (1..history.len())
        .filter(|&i| matches!(history[i], Msg::User { .. }) && is_pair_safe_cut(history, i))
        .collect();
    let cuts = if !user_cuts.is_empty() {
        user_cuts
    } else {
        // Long single-turn tool loop: fall back to pair-safe Assistant boundaries.
        (1..history.len()).filter(|&i| is_pair_safe_cut(history, i)).collect()
    };
    if cuts.is_empty() {
        return None;
    }

    // Pick the earliest safe cut whose kept tail fits within `target_kept_tokens`, or else drop as much old context
    // as possible while preserving the latest turn/pair.
    let cut = cuts
        .iter()
        .copied()
        .find(|&idx| history_tokens(&history[idx..]) <= target_kept_tokens)
        .unwrap_or_else(|| *cuts.last().expect("cuts is non-empty"));

    let summary = summarize_history(&history[..cut]);
    let recent = &history[cut..];
    let starts_with_user = matches!(recent.first(), Some(Msg::User { .. }));

    let mut compacted = Vec::with_capacity(recent.len() + if starts_with_user { 2 } else { 1 });
    compacted.push(Msg::User { text: format!("[Prior conversation summary]:\n{summary}") });
    if starts_with_user {
        compacted.push(Msg::Assistant {
            text: "Acknowledged. Proceeding with the goal and decisions preserved.".into(),
            calls: Vec::new(),
        });
    }
    compacted.extend(recent.iter().cloned());

    let after_tokens = history_tokens(&compacted);
    *history = compacted;
    Some(CompactionOutcome { before_tokens, after_tokens, summary, dropped_messages: cut })
}

#[cfg(test)]
mod tests {
    use harness_protocol::Call;
    use serde_json::json;

    use super::*;

    fn call(id: &str, name: &str) -> Call {
        Call { id: id.into(), name: name.into(), args: json!({"path": "src/lib.rs"}), thought_signatures: None }
    }

    fn assert_no_orphaned_tool_results(history: &[Msg]) {
        let mut seen_calls = HashSet::new();
        for msg in history {
            match msg {
                Msg::Assistant { calls, .. } => {
                    for c in calls {
                        seen_calls.insert(c.id.as_str());
                    }
                }
                Msg::ToolResult { id, .. } => {
                    assert!(seen_calls.contains(id.as_str()), "orphaned ToolResult `{id}` in {history:?}");
                }
                Msg::User { .. } => {}
            }
        }
    }

    #[test]
    fn short_output_is_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let out = compact("hello", 6_000, dir.path());
        assert_eq!(out, Compacted { text: "hello".into(), offloaded: None });
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn digests_are_one_line() {
        let d = digest("\n\nerror[E0432]: unresolved import\n  --> src/lib.rs\n");
        assert!(d.starts_with("error[E0432]: unresolved import") && !d.contains('\n'));
    }

    #[test]
    fn aging_follows_the_provider_profile() {
        let big = "line\n".repeat(100);
        let ollama = Profile::for_model("llama3:8b");
        let claude = Profile::for_model("claude-x");
        let gemini = Profile::for_model("gemini-x");
        assert!(age("run_command", &big, 2, &ollama).is_some());
        assert!(age("run_command", &big, 2, &claude).is_none());
        assert!(age("run_command", &big, 4, &claude).is_some());
        assert!(age("run_command", &big, 4, &gemini).is_none()); // Gemini ages raw reads only
        assert!(age("read_file", &big, 4, &gemini).is_some());
        assert!(age("read_file", "tiny", 9, &ollama).is_none());
        let aged = age("read_file", &big, 4, &gemini).unwrap();
        assert!(age("read_file", &aged, 9, &gemini).is_none(), "ageing is idempotent");
    }

    #[test]
    fn threshold_is_eighty_percent_of_window() {
        assert_eq!(compaction_threshold(200_000), 160_000);
        assert_eq!(compaction_threshold(65_536), 52_428);
        assert_eq!(compaction_threshold(1_048_576), 838_860);
    }

    #[test]
    fn b4_never_orphans_tool_results_across_turn_boundaries() {
        // Shape that broke the old `len - 4` slicer: 2 turns, second turn has 3 parallel tool calls.
        let mut history = vec![
            Msg::User { text: format!("turn 1 {}", "x".repeat(400)) },
            Msg::Assistant { text: "ok 1".into(), calls: Vec::new() },
            Msg::User { text: "turn 2".into() },
            Msg::Assistant { text: String::new(), calls: vec![call("c1", "read_file"), call("c2", "read_file"), call("c3", "read_file")] },
            Msg::ToolResult { id: "c1".into(), output: "r1".into() },
            Msg::ToolResult { id: "c2".into(), output: "r2".into() },
            Msg::ToolResult { id: "c3".into(), output: "r3".into() },
            Msg::Assistant { text: "done".into(), calls: Vec::new() },
        ];
        let outcome = compact_history(&mut history, 120).expect("compacts at 0.8 * 120 = 96 tokens");
        assert!(outcome.after_tokens < outcome.before_tokens);
        assert_no_orphaned_tool_results(&history);
        // Kept turn 2 intact starting at Msg::User("turn 2").
        assert!(matches!(&history[2], Msg::User { text } if text == "turn 2"));
        assert!(history.iter().any(|m| matches!(m, Msg::ToolResult { id, .. } if id == "c1")));
    }

    #[test]
    fn single_turn_tool_loop_compacts_at_pair_boundary_without_consecutive_assistants() {
        let big = "y".repeat(600);
        let mut history = vec![
            Msg::User { text: "initial goal".into() },
            Msg::Assistant { text: String::new(), calls: vec![call("c1", "read_file")] },
            Msg::ToolResult { id: "c1".into(), output: big.clone() },
            Msg::Assistant { text: String::new(), calls: vec![call("c2", "read_file")] },
            Msg::ToolResult { id: "c2".into(), output: "small".into() },
        ];
        let outcome = compact_history(&mut history, 200).expect("compacts");
        assert!(outcome.after_tokens < outcome.before_tokens);
        assert_no_orphaned_tool_results(&history);
        assert!(matches!(&history[0], Msg::User { text } if text.contains("initial goal")));
        assert!(matches!(&history[1], Msg::Assistant { calls, .. } if calls.len() == 1 && calls[0].id == "c2"));
        assert!(matches!(&history[2], Msg::ToolResult { id, .. } if id == "c2"));
    }

    #[test]
    fn repeated_compaction_preserves_original_goal() {
        let mut history = vec![
            Msg::User { text: "fix cache eviction".into() },
            Msg::Assistant { text: "working".into(), calls: Vec::new() },
            Msg::User { text: "step 2".into() },
            Msg::Assistant { text: "still working".into(), calls: Vec::new() },
            Msg::User { text: "step 3".into() },
        ];
        force_compact_history(&mut history).unwrap();
        history.push(Msg::Assistant { text: "done 3".into(), calls: Vec::new() });
        history.push(Msg::User { text: "step 4".into() });
        let second = force_compact_history(&mut history).unwrap();
        assert!(second.summary.contains("Goal: fix cache eviction"), "{}", second.summary);
    }

    #[test]
    fn age_history_preserves_hosted_prompt_caches_and_ages_small_local_models() {
        let big = "line\n".repeat(100);
        let base = vec![
            Msg::User { text: "t1".into() },
            Msg::Assistant { text: String::new(), calls: vec![call("c1", "read_file")] },
            Msg::ToolResult { id: "c1".into(), output: big.clone() },
            Msg::User { text: "t2".into() },
            Msg::User { text: "t3".into() },
            Msg::User { text: "t4".into() },
            Msg::User { text: "t5".into() },
        ];
        for model in ["claude-sonnet-5-5", "gemini-3-pro", "gpt-5"] {
            let mut h = base.clone();
            age_history(&mut h, &Profile::for_model(model));
            assert!(matches!(&h[2], Msg::ToolResult { output, .. } if output == &big), "{model} should stay append-only");
        }
        let mut local = base;
        age_history(&mut local, &Profile::for_model("llama3.1:8b"));
        assert!(matches!(&local[2], Msg::ToolResult { output, .. } if output.contains("…[aged:")), "small local ollama should age");
    }
}
