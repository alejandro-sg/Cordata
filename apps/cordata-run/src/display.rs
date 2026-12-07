//! Event formatting, usage tables, and per-run `events.ndjson` recording.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cordata_orchestrator::machine::{self, EventListener};
use harness_protocol::{RunEvent, encode_ndjson_line};
use serde_json::Value;

use crate::status;

/// Where a run's live typed `RunEvent` NDJSON stream is written (for `attach --json`).
pub fn events_path(home: &Path, run_id: &str) -> PathBuf {
    machine::artifacts_dir(home, run_id).join("events.ndjson")
}

/// The most `events.ndjson` grows to; past it, events are no longer recorded (the run's ledger keeps its own).
pub const EVENTS_MAX_BYTES: u64 = 16 << 20;

/// Appends one typed [`RunEvent`] as an NDJSON line to `path` (owner-only `0600`). Only events the kernel keeps
/// durably are recorded: `worker` events carry a worker's raw output and stay live-only, as in the ledger. Every line
/// goes through the one redactor (H-14), and the file stops growing at [`EVENTS_MAX_BYTES`].
pub fn append_event(path: &Path, event: &RunEvent) {
    use std::os::unix::fs::OpenOptionsExt as _;
    if event.kind == harness_protocol::RunEventKind::Worker {
        return;
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() >= EVENTS_MAX_BYTES) {
        return;
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // M8c: the board's clock. Every recorded event carries when it was recorded, unless it already says.
    let mut event = event.clone();
    if !event.fields.contains_key("ts")
        && let Ok(d) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
    {
        event.fields.insert("ts".into(), serde_json::json!((d.as_secs_f64() * 1000.0).round() / 1000.0));
    }
    let Ok(line) = encode_ndjson_line(&event) else { return };
    let (line, _) = harness_security::redact::scrub(&line);
    if let Ok(mut out) = std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(path) {
        let _ = out.write_all(line.as_bytes());
        let _ = out.flush();
    }
}

/// Python's `str()` of a JSON value, for the `k=v` event lines.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        other => other.to_string(),
    }
}

/// `usage 4 call(s) · 12k tokens · $0.0310 — plan 1, execute 2, audit 1` — one line for a `usage` event.
pub fn usage_summary(rows: &[Value]) -> String {
    let totals = status::usage_totals(rows);
    let mut by_role: Vec<(String, i64)> = Vec::new();
    for row in rows {
        let role = row.get("role").map_or("None".to_owned(), py_str);
        let calls = row.get("calls").and_then(Value::as_i64).unwrap_or(0);
        match by_role.iter_mut().find(|(r, _)| *r == role) {
            Some((_, n)) => *n += calls,
            None => by_role.push((role, calls)),
        }
    }
    let roles = by_role.iter().map(|(r, n)| format!("{r} {n}")).collect::<Vec<_>>().join(", ");
    format!(
        "usage {} call(s) · {} tokens · ${:.4}{}",
        totals["calls"],
        status::compact(totals["tokens"].as_f64().unwrap_or(0.0)),
        totals["cost_usd"].as_f64().unwrap_or(0.0),
        if roles.is_empty() { String::new() } else { format!(" — {roles}") }
    )
}

/// Prints one typed [`RunEvent`] as NDJSON (`as_json`) or human-readable terminal lines.
pub fn print_run_event(as_json: bool, last_usage: &mut String, ev: &RunEvent) {
    let event = RunEvent::to_value(ev.kind, &ev.run_id, Value::Object(ev.fields.clone()));
    let kind = ev.kind.as_str();
    if as_json {
        println!("{event}");
    } else if kind == "usage" {
        let pods = event.get("pods").and_then(Value::as_array).cloned().unwrap_or_default();
        let line = usage_summary(&pods);
        if *last_usage != line {
            println!("  {line}");
            *last_usage = line;
        }
    } else if let Some(line) = human_line(kind, &event) {
        println!("{line}");
    }
}

/// One sentence for an event a person follows on a terminal; `None` for events that only `--json` shows.
pub fn human_line(kind: &str, event: &Value) -> Option<String> {
    let s = |k: &str| event.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let step = s("step_id");
    let first_line = |k: &str| s(k).lines().next().unwrap_or("").chars().take(160).collect::<String>();
    Some(match kind {
        "state" => {
            let mut detail: Vec<String> = Vec::new();
            match s("verdict").as_str() {
                "" => {}
                "accept (deterministic checks)" | "accept(tier1)" => detail.push("accepted on the deterministic checks".into()),
                v => detail.push(format!("verdict {v}")),
            }
            for (key, label) in [("round", "round"), ("recovery", "recovery"), ("drift_retry", "retry"), ("replan", "replan")] {
                if let Some(n) = event.get(key).and_then(Value::as_i64) {
                    detail.push(format!("{label} {n}"));
                }
            }
            if !s("reason").is_empty() {
                detail.push(first_line("reason"));
            }
            let detail = if detail.is_empty() { String::new() } else { format!(" ({})", detail.join(", ")) };
            format!("· {}{detail}", s("state"))
        }
        "step_dispatch" => {
            let cap = event.get("budget_usd").and_then(Value::as_f64).map_or(String::new(), |c| format!(" (cap ${c:.2})"));
            let handoff = if s("handoff").is_empty() { "" } else { " · picks up a handoff" };
            format!("▸ {step} → {}{cap}{handoff}", s("worker"))
        }
        "step_result" => {
            let secs = event.get("duration_s").and_then(Value::as_f64).map_or(String::new(), |d| format!(" {d:.0}s"));
            if s("status") == "completed" {
                let cost = event.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
                let files = event.get("files").and_then(Value::as_array).map_or(0, Vec::len);
                format!("✓ {step} done{secs} · ${cost:.2} · {files} file{}", if files == 1 { "" } else { "s" })
            } else {
                let why = first_line("error");
                format!("✗ {step} {}{secs}{}", s("status"), if why.is_empty() { String::new() } else { format!(" · {why}") })
            }
        }
        "handoff" => {
            let to = s("to_worker");
            format!("⇄ {step} handoff {} → {} ({})", s("from_worker"), if to.is_empty() { "nobody yet" } else { &to }, s("reason"))
        }
        "rollback" => {
            let files = event.get("files").and_then(Value::as_array).map_or(0, Vec::len);
            if event.get("skipped").and_then(Value::as_bool) == Some(true) {
                format!("↶ {step} rollback skipped")
            } else if event.get("ok").and_then(Value::as_bool) == Some(true) {
                format!("↶ {step} rolled back {files} file{}", if files == 1 { "" } else { "s" })
            } else {
                format!("↶ {step} rollback failed")
            }
        }
        "paused" => {
            let at = if step.is_empty() { String::new() } else { format!(" at {step}") };
            format!("‖ paused{at}: {}", s("reason").replace('_', " "))
        }
        "budget_exhausted" => format!("$ {step} budget spent: the step stops here"),
        _ => return None,
    })
}

/// The event listener for a run on a terminal: one line per state change or worker dispatch, or NDJSON.
pub fn printer(as_json: bool) -> EventListener {
    let last_usage = std::sync::Mutex::new(String::new());
    Arc::new(move |event: Value| {
        if let Ok(ev) = RunEvent::from_value(event) {
            let mut last = last_usage.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            print_run_event(as_json, &mut last, &ev);
        }
    })
}

pub fn usage_table(rows: &[Value]) -> Vec<String> {
    let header = ["role", "worker", "calls", "tokens in", "tokens out", "cost"].map(String::from);
    let int = |r: &Value, k: &str| r.get(k).and_then(Value::as_i64).unwrap_or(0).to_string();
    let body: Vec<[String; 6]> = rows
        .iter()
        .map(|r| {
            [
                r.get("role").map_or("None".into(), py_str),
                r.get("worker").map_or("None".into(), py_str),
                int(r, "calls"),
                int(r, "tokens_in"),
                int(r, "tokens_out"),
                format!("${:.4}", r.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0)),
            ]
        })
        .collect();
    let widths: Vec<usize> = (0..6)
        .map(|i| std::iter::once(&header).chain(body.iter()).map(|row| row[i].chars().count()).max().unwrap_or(0))
        .collect();
    let fmt = |row: &[String; 6]| {
        let cells: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(i, c)| if i < 2 { format!("{c:<w$}", w = widths[i]) } else { format!("{c:>w$}", w = widths[i]) })
            .collect();
        format!("  {}", cells.join("  "))
    };
    std::iter::once(fmt(&header)).chain(body.iter().map(fmt)).collect()
}

#[cfg(test)]
mod events_file {
    use super::*;
    use harness_protocol::RunEventKind;

    fn event(kind: RunEventKind, fields: serde_json::Value) -> RunEvent {
        serde_json::from_value(serde_json::to_value(RunEvent::to_value(kind, "run-1", fields)).unwrap()).unwrap()
    }

    /// Progress reads as sentences: no `k=v`, no `None`.
    #[test]
    fn events_print_as_one_sentence_each() {
        use serde_json::json as j;
        let line = |kind: &str, v: Value| human_line(kind, &v).unwrap();
        assert_eq!(
            line("step_dispatch", j!({"step_id": "s2", "worker": "antigravity:gemini-4-neon-high", "budget_usd": 0.4, "budget_tokens": null, "handoff": null})),
            "▸ s2 → antigravity:gemini-4-neon-high (cap $0.40)"
        );
        assert_eq!(
            line("step_result", j!({"step_id": "s2", "status": "completed", "duration_s": 41.2, "cost_usd": 0.12, "files": ["a", "b", "c"], "error": null})),
            "✓ s2 done 41s · $0.12 · 3 files"
        );
        assert_eq!(
            line("step_result", j!({"step_id": "s2", "status": "failed", "duration_s": 41.0, "error": "exit 1\nmore"})),
            "✗ s2 failed 41s · exit 1"
        );
        assert_eq!(
            line("handoff", j!({"step_id": "s2", "from_worker": "claude_code", "to_worker": "antigravity", "reason": "usage_low"})),
            "⇄ s2 handoff claude_code → antigravity (usage_low)"
        );
        assert_eq!(line("state", j!({"state": "done", "verdict": "accept(tier1)"})), "· done (accepted on the deterministic checks)");
        assert_eq!(line("state", j!({"state": "execute", "round": 2})), "· execute (round 2)");
        assert!(human_line("worker", &j!({})).is_none());
        let text = line("step_dispatch", j!({"step_id": "s1", "handoff": null}));
        assert!(!text.contains("None") && !text.contains('='), "{text}");
    }

    /// A worker's raw output never reaches the file, and what does is scrubbed (review finding on M7).
    #[test]
    fn only_durable_scrubbed_events_are_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.ndjson");
        let key = format!("sk-ant-api03-{}", "Q".repeat(40));
        append_event(&path, &event(RunEventKind::Worker, serde_json::json!({"payload": {"text": key}})));
        assert!(!path.exists(), "worker events stay live-only");
        append_event(&path, &event(RunEventKind::StepResult, serde_json::json!({"reason": format!("failed: {key}")})));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(&key) && text.contains("[REDACTED]"), "{text}");
        std::fs::write(&path, vec![b'x'; EVENTS_MAX_BYTES as usize]).unwrap();
        append_event(&path, &event(RunEventKind::StepResult, serde_json::json!({})));
        assert_eq!(std::fs::metadata(&path).unwrap().len(), EVENTS_MAX_BYTES, "capped");
    }
}
