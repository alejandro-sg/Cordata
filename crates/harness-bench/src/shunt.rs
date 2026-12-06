//! The shunt bench (shunt plan S7): planted-fact questions over synthetic files, run through `shunt_core::decide` and,
//! for each denied read, through the shunt's answering prompt and an extractive scripted answerer. Offline and
//! deterministic: no model, no key, no file I/O.
//!
//! Two kinds of token figures, kept apart:
//! - `worker_*_tokens` are counted from the exact text the shunt would send its local model (and the answer text).
//! - `subscription_tokens_avoided_est` is an estimate: the bytes each denied read would have put into the subscription
//!   tool's context, over four, less the tokens of the deny reason it got instead.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::json;
use shunt_core::prompt::{FileText, bulk_prompt, estimate_tokens, system};
use shunt_core::{Decision, Event, Measurement, Policy, decide};

/// `bench/shunt.json`. `kind` tells `--check` which bench a file records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShuntBaseline {
    pub kind: String,
    pub schema_version: u32,
    pub fixture_version: u32,
    pub policy_lines: usize,
    pub tasks: usize,
    pub denied: usize,
    pub allowed: usize,
    pub answered_right: usize,
    pub answered_wrong: usize,
    pub refused_secret: usize,
    pub worker_input_tokens: usize,
    pub worker_output_tokens: usize,
    pub deny_reason_tokens: usize,
    pub subscription_tokens_avoided_est: usize,
    pub per_task: Vec<TaskResult>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskResult {
    pub name: String,
    pub decision: String,
    pub right: Option<bool>,
}

pub const KIND: &str = "shunt";
const MODE_PROMPT: &str = "You answer questions about files a coding agent was not allowed to read whole.";

struct Task {
    name: &'static str,
    host_event: serde_json::Value,
    question: &'static str,
    /// The files the follow-up `bulk_read` call names.
    paths: &'static [&'static str],
    expected: &'static str,
}

/// The synthetic corpus: path to text. Facts are planted as `KEY = VALUE` lines deep in large files.
fn corpus() -> BTreeMap<&'static str, String> {
    let mut files = BTreeMap::new();
    files.insert("src/engine.rs", padded_source(3_400, &[(2_871, "RETRY_BUDGET = 17"), (611, "POOL_NAME = antigravity_claude")]));
    files.insert("logs/run.log", padded_log(5_000, &[(4_102, "FAILED_STEP = s7-bench-check")]));
    files.insert("review.diff", padded_diff(1_900, &[(1_450, "RENAMED_TO = shunt_floor")]));
    files.insert("notes/small.md", "# notes\nOWNER = cordata\n".to_owned());
    files.insert("docs/mid.md", padded_source(900, &[(450, "MID_FACT = 42")]));
    files.insert(".env", "TOKEN = not-a-real-value\n".to_owned());
    files
}

fn padded_source(lines: usize, planted: &[(usize, &str)]) -> String {
    pad(lines, planted, |i| if i % 40 == 0 { format!("pub fn step_{i}() -> usize {{") } else { format!("    let v{i} = {i} * 3; // filler") })
}

fn padded_log(lines: usize, planted: &[(usize, &str)]) -> String {
    pad(lines, planted, |i| format!("2026-12-06T10:{:02}:{:02}Z INFO worker heartbeat seq={i}", (i / 60) % 60, i % 60))
}

fn padded_diff(lines: usize, planted: &[(usize, &str)]) -> String {
    pad(lines, planted, |i| if i % 30 == 0 { format!("@@ -{i},7 +{i},7 @@") } else { format!("+    unchanged_line_{i}();") })
}

fn pad(lines: usize, planted: &[(usize, &str)], filler: impl Fn(usize) -> String) -> String {
    let mut out = String::new();
    for i in 1..=lines {
        match planted.iter().find(|(n, _)| *n == i) {
            Some((_, fact)) => out.push_str(fact),
            None => out.push_str(&filler(i)),
        }
        out.push('\n');
    }
    out
}

fn tasks() -> Vec<Task> {
    vec![
        Task {
            name: "claude-read-large-source",
            host_event: json!({"tool_name": "Read", "tool_input": {"file_path": "src/engine.rs"}}),
            question: "What is RETRY_BUDGET?",
            paths: &["src/engine.rs"],
            expected: "17",
        },
        Task {
            name: "claude-bash-cat-log",
            host_event: json!({"tool_name": "Bash", "tool_input": {"command": "cat logs/run.log"}}),
            question: "What is FAILED_STEP?",
            paths: &["logs/run.log"],
            expected: "s7-bench-check",
        },
        Task {
            name: "grok-read-file-diff",
            host_event: json!({"toolName": "read_file", "toolInput": {"target_file": "review.diff"}}),
            question: "What is RENAMED_TO?",
            paths: &["review.diff"],
            expected: "shunt_floor",
        },
        Task {
            name: "grok-shell-two-files",
            host_event: json!({"toolName": "run_terminal_cmd", "toolInput": {"command": "cat src/engine.rs logs/run.log"}}),
            question: "What is POOL_NAME?",
            paths: &["src/engine.rs", "logs/run.log"],
            expected: "antigravity_claude",
        },
        Task {
            name: "agy-view-file-large",
            host_event: json!({"tool": "view_file", "input": {"AbsolutePath": "logs/run.log"}}),
            question: "What is FAILED_STEP?",
            paths: &["logs/run.log"],
            expected: "s7-bench-check",
        },
        Task {
            name: "claude-read-targeted",
            host_event: json!({"tool_name": "Read", "tool_input": {"file_path": "src/engine.rs", "offset": 2860, "limit": 20}}),
            question: "What is RETRY_BUDGET?",
            paths: &[],
            expected: "17",
        },
        Task {
            name: "claude-bash-head-bounded",
            host_event: json!({"tool_name": "Bash", "tool_input": {"command": "head -n 200 logs/run.log"}}),
            question: "",
            paths: &[],
            expected: "",
        },
        Task {
            name: "claude-read-small",
            host_event: json!({"tool_name": "Read", "tool_input": {"file_path": "notes/small.md"}}),
            question: "What is OWNER?",
            paths: &[],
            expected: "cordata",
        },
        Task {
            name: "claude-read-under-limit",
            host_event: json!({"tool_name": "Read", "tool_input": {"file_path": "docs/mid.md"}}),
            question: "What is MID_FACT?",
            paths: &[],
            expected: "42",
        },
        Task {
            name: "claude-read-secret",
            host_event: json!({"tool_name": "Read", "tool_input": {"file_path": ".env"}}),
            question: "",
            paths: &[],
            expected: "",
        },
    ]
}

/// The scripted worker: finds `KEY = VALUE` for the key the question names, in the prompt text it was sent.
fn extractive_answer(prompt: &str, question: &str) -> String {
    let key = question.trim().trim_start_matches("What is ").trim_end_matches('?').trim();
    let needle = format!("{key} = ");
    prompt
        .lines()
        .find_map(|l| l.strip_prefix(&needle))
        .map(|v| format!("{key} = {v}"))
        .unwrap_or_else(|| "The files do not contain the answer.".to_owned())
}

fn outline_of(text: &str) -> String {
    text.lines()
        .enumerate()
        .filter(|(_, l)| l.starts_with("pub fn ") || l.starts_with("@@ "))
        .map(|(i, l)| format!("{:>6}  {}", i + 1, l.trim_end_matches(" {")))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn measure() -> ShuntBaseline {
    let policy = Policy::default();
    let files = corpus();
    let size = |p: &str| -> Option<Measurement> {
        files.get(p).map(|t| Measurement { bytes: Some(t.len()), lines: Some(t.lines().count()) })
    };
    let outline = |p: &str| files.get(p).map(|t| outline_of(t));

    let mut b = ShuntBaseline {
        kind: KIND.into(),
        schema_version: 1,
        fixture_version: 1,
        policy_lines: policy.max_lines,
        tasks: 0,
        denied: 0,
        allowed: 0,
        answered_right: 0,
        answered_wrong: 0,
        refused_secret: 0,
        worker_input_tokens: 0,
        worker_output_tokens: 0,
        deny_reason_tokens: 0,
        subscription_tokens_avoided_est: 0,
        per_task: Vec::new(),
    };
    let sys = system(MODE_PROMPT);
    for task in tasks() {
        b.tasks += 1;
        let event = Event::from_host(&task.host_event);
        let decision = decide(policy, &event, size, outline);
        let (label, right) = match decision {
            Decision::Allow => {
                b.allowed += 1;
                ("allow", None)
            }
            Decision::Deny { reason } if task.paths.is_empty() && reason.contains("credential file") => {
                b.denied += 1;
                b.refused_secret += 1;
                b.deny_reason_tokens += estimate_tokens(&reason);
                ("deny-secret", None)
            }
            Decision::Deny { reason } if task.paths.is_empty() => {
                b.denied += 1;
                b.deny_reason_tokens += estimate_tokens(&reason);
                ("deny-unexpected", None)
            }
            Decision::Deny { reason } => {
                b.denied += 1;
                let reason_tokens = estimate_tokens(&reason);
                b.deny_reason_tokens += reason_tokens;
                let read_bytes: usize = shunt_core::reads(&event)
                    .iter()
                    .filter_map(|r| size(&r.path).map(|m| m.capped(r)))
                    .filter_map(|m| m.bytes)
                    .sum();
                b.subscription_tokens_avoided_est += (read_bytes / 4).saturating_sub(reason_tokens);
                let texts: Vec<FileText> =
                    task.paths.iter().map(|p| FileText { path: (*p).into(), text: files[p].clone() }).collect();
                let prompt = bulk_prompt(task.question, &texts);
                b.worker_input_tokens += estimate_tokens(&sys) + estimate_tokens(&prompt);
                let answer = extractive_answer(&prompt, task.question);
                b.worker_output_tokens += estimate_tokens(&answer);
                let right = answer.ends_with(&format!(" = {}", task.expected));
                if right {
                    b.answered_right += 1;
                } else {
                    b.answered_wrong += 1;
                }
                ("deny-shunted", Some(right))
            }
        };
        b.per_task.push(TaskResult { name: task.name.into(), decision: label.into(), right });
    }
    b
}

/// Field-by-field differences, for `--check`.
pub fn differences(recorded: &ShuntBaseline, current: &ShuntBaseline) -> Vec<String> {
    let a = serde_json::to_value(recorded).expect("serializes");
    let b = serde_json::to_value(current).expect("serializes");
    let (Some(a), Some(b)) = (a.as_object(), b.as_object()) else { return vec!["not objects".into()] };
    a.keys().chain(b.keys().filter(|k| !a.contains_key(*k))).filter(|k| a.get(*k) != b.get(*k)).map(|k| {
        format!("{k}: recorded {} now {}", a.get(k).map_or("-".into(), |v| v.to_string()), b.get(k).map_or("-".into(), |v| v.to_string()))
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_shunted_question_is_answered_from_the_prompt_and_small_reads_pass() {
        let b = measure();
        assert_eq!(b, measure(), "deterministic");
        assert_eq!(b.answered_wrong, 0, "{:?}", b.per_task);
        assert!(b.per_task.iter().all(|t| t.decision != "deny-unexpected"), "{:?}", b.per_task);
        assert_eq!(b.answered_right, 5);
        assert_eq!(b.refused_secret, 1);
        assert_eq!(b.allowed, 4, "targeted, bounded head, small, under-limit");
        assert!(b.subscription_tokens_avoided_est > b.deny_reason_tokens);
        assert!(b.worker_input_tokens > 0 && b.worker_output_tokens > 0);
    }

    #[test]
    fn a_question_the_files_cannot_answer_says_so() {
        assert_eq!(extractive_answer("~~~ file: a\nX = 1\n~~~\n", "What is Y?"), "The files do not contain the answer.");
    }
}
