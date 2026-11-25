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

fn kv(event: &Value, skip: &[&str]) -> String {
    event
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| !skip.contains(&k.as_str()))
        .map(|(k, v)| format!(" {k}={}", py_str(v)))
        .collect()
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
    } else if kind == "state" {
        println!("[{}]{}", event.get("state").and_then(Value::as_str).unwrap_or(""), kv(&event, &["kind", "run_id", "state", "ts"]));
    } else if ["step_dispatch", "step_result", "handoff", "rollback", "paused", "budget_exhausted"].contains(&kind) {
        println!("  {kind}{}", kv(&event, &["kind", "run_id"]));
    }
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
